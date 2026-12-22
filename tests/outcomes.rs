mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use annona::assignment::{route_with_assignment_at, AssignmentFilters};
use annona::httpclient::HttpTimeouts;
use annona::mcp::{call_tool, compact_route, McpContext};
use annona::outcomes::{self, Clock, RefreshCycle, RefreshTimings, RoutingOutcomes, ATTEMPT_KEY, CACHE_KEY};
use annona::pacing::{apply_cross_provider_offload, evaluate_pool_pacing, PacingInput, RouteRequest};
use annona::plan::{plan_batch, PlanRequest};
use annona::store::Store;
use serde_json::{json, Value};
use support::test_config;

const NOW: f64 = 1_800_000_000.0;
const HOUR: f64 = 3600.0;
const SECRET_TOKEN: &str = "tabularium-secret-token-value-12345";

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

fn named_pool(pool_id: &str, pool_pacing: &Value) -> Value {
    let (provider, model) = match pool_id {
        "claude" => ("claude", "claude-sonnet-5-6"),
        "antigravity-3p" => ("antigravity", "claude-opus-5-5"),
        "antigravity-gemini" => ("antigravity", "gemini-4-neon"),
        "cursor-grok" => ("cursor", "grok-4.7"),
        other => panic!("unknown pool {other}"),
    };
    json!({"pool_id": pool_id, "label": pool_id, "provider": provider, "models": [model], "pacing": pool_pacing})
}

fn overview(pools: Vec<(&str, Value)>) -> Value {
    let mut entries: Vec<Value> = pools.iter().map(|(pool_id, pool_pacing)| named_pool(pool_id, pool_pacing)).collect();
    apply_cross_provider_offload(&mut entries);
    json!({"version": annona::VERSION, "ts": NOW, "pools": entries})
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

fn route_for(store: &Store, overview: &Value, role: &str, importance: Option<&str>, filters: &AssignmentFilters) -> Value {
    let request = RouteRequest { task_kind: "general", role: Some(role), urgency: "normal", importance };
    route_with_assignment_at(store, overview, &request, filters, NOW).unwrap()
}

fn without_route_id(mut route: Value) -> Value {
    route["assignment"]["route_id"] = Value::Null;
    route
}

fn group(role: &str, provider: &str, model: &str, counts: [i64; 5]) -> Value {
    let [n, accepted, rework, rejected, infra] = counts;
    json!({
        "role": role, "provider": provider, "model": model, "n": n, "accepted": accepted,
        "rework_required": rework, "rejected": rejected, "infrastructure_failure": infra,
        "unknown": n - accepted - rework - rejected - infra, "median_duration_sec": 100.0,
    })
}

fn cache(store: &Store, ts: f64, groups: Vec<Value>) {
    let parsed = RoutingOutcomes::from_payload(&json!({"groups": groups})).unwrap();
    store.save_state(CACHE_KEY, ts, &parsed.to_payload()).unwrap();
}

fn grok_vs_gemini(grok_accepted: i64, gemini_accepted: i64) -> Vec<Value> {
    vec![
        group("review", "cursor", "grok-4.7", [20, grok_accepted, 20 - grok_accepted, 0, 0]),
        group("review", "antigravity", "gemini-4-neon", [20, gemini_accepted, 20 - gemini_accepted, 0, 0]),
    ]
}

fn target_pool(route: &Value) -> String {
    route["assignment"]["target"]["pool_id"].as_str().unwrap().to_string()
}

#[test]
fn tie_break_prefers_the_pool_with_better_observed_acceptance() {
    let (_directory, store) = open_store();
    let baseline = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&baseline), "cursor-grok");
    assert_eq!(baseline["assignment"]["reason"], "best_fit");

    cache(&store, NOW, grok_vs_gemini(8, 18));
    let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "antigravity-gemini");
    assert_eq!(result["assignment"]["reason"], "outcome_tiebreak");
    assert_eq!(result["candidates"][0]["pool_id"], "antigravity-gemini");
    assert_eq!(result["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(result["outcome_tiebreak"]["from_pool"], "cursor-grok");
    assert_eq!(result["outcome_tiebreak"]["to_pool"], "antigravity-gemini");
    assert_eq!(result["assignment"]["fallback"]["pool_id"], "cursor-grok");
    let observed = &result["candidates"][0]["observed_outcomes"];
    assert_eq!(observed["n"], 20);
    assert_eq!(observed["acceptance_rate"].as_f64(), Some(0.9));
    assert_eq!(observed["rework_rate"].as_f64(), Some(0.1));
    assert_eq!(observed["infra_failure_rate"].as_f64(), Some(0.0));
    let stored = store.load_route_decision(result["assignment"]["route_id"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!(stored["reason"], "outcome_tiebreak");
}

#[test]
fn tie_break_needs_at_least_ten_samples_on_both_sides() {
    let (_directory, store) = open_store();
    let baseline = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    for (grok_n, gemini_n) in [(9, 20), (20, 9), (5, 5)] {
        cache(
            &store,
            NOW,
            vec![
                group("review", "cursor", "grok-4.7", [grok_n, grok_n / 4, grok_n - grok_n / 4, 0, 0]),
                group("review", "antigravity", "gemini-4-neon", [gemini_n, gemini_n, 0, 0, 0]),
            ],
        );
        let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
        assert_eq!(target_pool(&result), "cursor-grok", "grok n={grok_n} gemini n={gemini_n}");
        assert_eq!(result["assignment"]["reason"], "best_fit");
        assert!(result.get("outcome_tiebreak").is_none());
        assert_eq!(result["candidates"][0]["pool_id"], baseline["candidates"][0]["pool_id"]);
    }
}

#[test]
fn tie_break_ignores_differences_below_the_margin() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [100, 90, 10, 0, 0]),
            group("review", "antigravity", "gemini-4-neon", [100, 94, 6, 0, 0]),
        ],
    );
    let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "cursor-grok");
    assert_eq!(result["assignment"]["reason"], "best_fit");

    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [100, 90, 10, 0, 0]),
            group("review", "antigravity", "gemini-4-neon", [100, 95, 5, 0, 0]),
        ],
    );
    let at_margin = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&at_margin), "antigravity-gemini");
    assert_eq!(at_margin["assignment"]["reason"], "outcome_tiebreak");
}

#[test]
fn high_and_critical_importance_keep_the_quality_first_pick_despite_bad_stats() {
    let (_directory, store) = open_store();
    for importance in ["high", "critical"] {
        let before = route_for(&store, &all_surge(), "review", Some(importance), &AssignmentFilters::default());
        cache(&store, NOW, grok_vs_gemini(2, 19));
        let after = route_for(&store, &all_surge(), "review", Some(importance), &AssignmentFilters::default());
        assert_eq!(target_pool(&after), target_pool(&before), "{importance}");
        assert_eq!(after["assignment"]["reason"], "best_fit");
        assert_eq!(after["candidates"][0]["pool_id"], before["candidates"][0]["pool_id"]);
        assert!(after.get("outcome_tiebreak").is_none());
        assert!(after["candidates"][0]["observed_outcomes"].is_object());
        store.save_state(CACHE_KEY, 0.0, &json!({"groups": []})).unwrap();
    }
}

#[test]
fn quality_hold_is_never_overridden_by_outcomes() {
    let (_directory, store) = open_store();
    let cooldown = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(40.0),
        resets_at: Some(NOW + 12.0 * HOUR),
        five_hour_used_pct: Some(95.0),
        five_hour_resets_at: Some(NOW + 1200.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    let held_overview = overview(vec![
        ("claude", cooldown),
        ("antigravity-3p", surge()),
        ("antigravity-gemini", surge()),
        ("cursor-grok", surge()),
    ]);
    let before = route_for(&store, &held_overview, "strongest-judgment", None, &AssignmentFilters::default());
    assert_eq!(before["assignment"]["reason"], "quality_hold");
    cache(
        &store,
        NOW,
        vec![
            group("strongest-judgment", "claudeagent", "claude-fable-5-2", [30, 1, 29, 0, 0]),
            group("strongest-judgment", "antigravity", "gemini-4-neon", [30, 30, 0, 0, 0]),
        ],
    );
    let after = route_for(&store, &held_overview, "strongest-judgment", None, &AssignmentFilters::default());
    assert_eq!(after["assignment"]["decision"], "wait");
    assert_eq!(after["assignment"]["reason"], "quality_hold");
    assert_eq!(after["candidates"][0]["pool_id"], before["candidates"][0]["pool_id"]);
    assert!(after.get("outcome_tiebreak").is_none());
}

#[test]
fn infrastructure_failures_do_not_count_against_quality() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [20, 10, 0, 0, 10]),
            group("review", "antigravity", "gemini-4-neon", [20, 16, 4, 0, 0]),
        ],
    );
    let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "cursor-grok");
    let observed = &result["candidates"][0]["observed_outcomes"];
    assert_eq!(observed["n"], 20);
    assert_eq!(observed["quality_samples"], 10);
    assert_eq!(observed["acceptance_rate"].as_f64(), Some(1.0));
    assert_eq!(observed["rework_rate"].as_f64(), Some(0.0));
    assert_eq!(observed["infra_failure_rate"].as_f64(), Some(0.5));
}

#[test]
fn tie_break_never_picks_a_pool_the_assignment_filters_exclude() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [30, 30, 0, 0, 0]),
            group("review", "antigravity", "gemini-4-neon", [30, 3, 27, 0, 0]),
            group("review", "claudeagent", "claude-sonnet-5-6", [30, 4, 26, 0, 0]),
        ],
    );
    let grok_author = AssignmentFilters { author_family: Some("grok"), ..AssignmentFilters::default() };
    let result = route_for(&store, &all_surge(), "review", None, &grok_author);
    let pools: Vec<&str> = result["candidates"].as_array().unwrap().iter().map(|c| c["pool_id"].as_str().unwrap()).collect();
    assert!(!pools.contains(&"cursor-grok"));
    assert_ne!(target_pool(&result), "cursor-grok");
    assert_eq!(result["assignment"]["reason"], "best_fit");
}

#[test]
fn tie_break_only_compares_pools_with_equal_mode_and_dispatchability() {
    let (_directory, store) = open_store();
    cache(&store, NOW, grok_vs_gemini(5, 19));
    let mixed = overview(vec![("cursor-grok", surge()), ("antigravity-gemini", conserve())]);
    let result = route_for(&store, &mixed, "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "cursor-grok");
    assert_eq!(result["assignment"]["reason"], "best_fit");
}

#[test]
fn stale_or_missing_cache_leaves_routing_identical() {
    let (_directory, baseline_store) = open_store();
    let baseline = without_route_id(route_for(&baseline_store, &all_surge(), "review", None, &AssignmentFilters::default()));

    let (_directory, store) = open_store();
    cache(&store, NOW - 13.0 * HOUR, grok_vs_gemini(2, 19));
    let stale = without_route_id(route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default()));
    assert_eq!(stale, baseline);
    assert!(stale["candidates"][0].get("observed_outcomes").is_none());

    let (_directory, store) = open_store();
    store.save_state(CACHE_KEY, NOW, &json!({"unexpected": true})).unwrap();
    let malformed = without_route_id(route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default()));
    assert_eq!(malformed, baseline);
}

struct FakeTabularium {
    base_url: String,
    requests: Arc<AtomicUsize>,
    authorizations: Arc<Mutex<Vec<String>>>,
}

fn spawn_tabularium(status: u16, body: Value) -> FakeTabularium {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let authorizations = Arc::new(Mutex::new(Vec::new()));
    let (request_counter, seen) = (requests.clone(), authorizations.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut authorization = String::new();
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.trim().split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        authorization = value.trim().to_string();
                    }
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut discard = vec![0u8; length];
            let _ = reader.read_exact(&mut discard);
            if request_line.contains("/analytics/routing?since_days=30") {
                request_counter.fetch_add(1, Ordering::SeqCst);
                seen.lock().unwrap().push(authorization);
            }
            let text = body.to_string();
            let mut out = stream;
            let _ = write!(
                out,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    FakeTabularium { base_url, requests, authorizations }
}

fn config_for(directory: &std::path::Path, url: &str) -> annona::config::Config {
    let mut config = test_config(directory);
    config.tabularium_url = url.to_string();
    config
}

#[test]
fn collector_fetches_caches_for_six_hours_and_never_leaks_the_token() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server = spawn_tabularium(200, json!({"since_days": 30, "groups": grok_vs_gemini(8, 18)}));
    let (directory, store) = open_store();
    let config = config_for(directory.path(), &server.base_url);

    assert!(outcomes::refresh_if_stale(&config, &store, NOW));
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    assert_eq!(server.authorizations.lock().unwrap().as_slice(), [format!("Bearer {SECRET_TOKEN}")]);

    assert!(!outcomes::refresh_if_stale(&config, &store, NOW + 5.0 * HOUR));
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    assert!(outcomes::refresh_if_stale(&config, &store, NOW + 6.5 * HOUR));
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);

    let (_, cached) = store.load_state(CACHE_KEY).unwrap().unwrap();
    assert!(!cached.to_string().contains(SECRET_TOKEN));
    let routed = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(routed["assignment"]["reason"], "outcome_tiebreak");
    assert!(!routed.to_string().contains(SECRET_TOKEN));
    assert!(!format!("{config:?}").contains(SECRET_TOKEN));
}

#[test]
fn collector_failures_leave_the_route_output_unchanged() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let (_baseline_directory, baseline_store) = open_store();
    let baseline = without_route_id(route_for(&baseline_store, &all_surge(), "review", None, &AssignmentFilters::default()));

    let unreachable = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", unreachable.local_addr().unwrap());
    drop(unreachable);
    let server_error = spawn_tabularium(500, json!({"error": "boom"}));
    let garbage = spawn_tabularium(200, json!({"not_groups": []}));
    for url in [dead_url, server_error.base_url.clone(), garbage.base_url.clone(), String::new()] {
        let (directory, store) = open_store();
        let config = config_for(directory.path(), &url);
        assert!(!outcomes::refresh_if_stale(&config, &store, NOW), "{url}");
        assert!(store.load_state(CACHE_KEY).unwrap().is_none());
        let routed = without_route_id(route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default()));
        assert_eq!(routed, baseline, "{url}");
    }
}

#[test]
fn failed_fetch_is_not_retried_before_the_backoff_passes() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server_error = spawn_tabularium(500, json!({}));
    let (directory, store) = open_store();
    let config = config_for(directory.path(), &server_error.base_url);
    assert!(!outcomes::refresh_if_stale(&config, &store, NOW));
    assert!(!outcomes::refresh_if_stale(&config, &store, NOW + 60.0));
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 1);
    assert!(!outcomes::refresh_if_stale(&config, &store, NOW + outcomes::RETRY_BACKOFF_SECONDS + 1.0));
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 2);
}

#[test]
fn failed_refresh_keeps_a_still_usable_cache() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let (directory, store) = open_store();
    cache(&store, NOW - 7.0 * HOUR, grok_vs_gemini(8, 18));
    let server_error = spawn_tabularium(500, json!({}));
    let config = config_for(directory.path(), &server_error.base_url);
    assert!(!outcomes::refresh_if_stale(&config, &store, NOW));
    let routed = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(routed["assignment"]["reason"], "outcome_tiebreak");
}

#[test]
fn observed_rates_are_rounded_and_exclude_infrastructure_from_quality() {
    let stats = RoutingOutcomes::from_payload(&json!({"groups": [
        group("feature", "claudeAgent", "claude-sonnet-5-6", [13, 5, 3, 1, 2]),
        group("feature", "claudeAgent", "claude-sonnet-5-6", [7, 7, 0, 0, 0]),
    ]}))
    .unwrap();
    let observed = stats.observed("Feature", "claudeagent", "claude-sonnet-5-6").unwrap();
    assert_eq!(observed.sample_count, 20);
    assert_eq!(observed.quality_samples, 16);
    assert_eq!(observed.acceptance_rate, Some(0.75));
    assert_eq!(observed.rework_rate, Some(0.188));
    assert_eq!(observed.rejection_rate, Some(0.062));
    assert_eq!(observed.infra_failure_rate, Some(0.111));
    assert!(stats.observed("feature", "cursor", "grok-4.7").is_none());
    assert!(RoutingOutcomes::from_payload(&json!({"groups": "nope"})).is_none());
}

#[test]
fn compact_route_carries_observed_outcomes_only_when_present() {
    let (_directory, store) = open_store();
    let plain = compact_route(&route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default()));
    assert!(plain["recommended"].get("observed_outcomes").is_none());

    cache(&store, NOW, grok_vs_gemini(8, 18));
    let observed = compact_route(&route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default()));
    assert_eq!(observed["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(observed["recommended"]["observed_outcomes"]["n"], 20);
    let alternative = observed["alternatives"].as_array().unwrap().iter().find(|entry| entry["pool_id"] == "cursor-grok").unwrap();
    assert_eq!(alternative["observed_outcomes"]["acceptance_rate"].as_f64(), Some(0.4));
}

#[test]
fn infrastructure_heavy_pool_does_not_win_the_tie_break() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [20, 10, 10, 0, 0]),
            group("review", "antigravity", "gemini-4-neon", [60, 8, 0, 0, 52]),
        ],
    );
    let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "cursor-grok");
    assert_eq!(result["assignment"]["reason"], "best_fit");
    assert!(result.get("outcome_tiebreak").is_none());
    let gemini = result["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|candidate| candidate["pool_id"] == "antigravity-gemini")
        .unwrap();
    assert_eq!(gemini["observed_outcomes"]["n"], 60);
    assert_eq!(gemini["observed_outcomes"]["quality_samples"], 8);
    assert_eq!(gemini["observed_outcomes"]["infra_failure_rate"].as_f64(), Some(0.867));
}

#[test]
fn unknown_heavy_pool_is_not_penalised_for_unsettled_work() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [20, 12, 8, 0, 0]),
            group("review", "antigravity", "gemini-4-neon", [200, 20, 0, 0, 0]),
        ],
    );
    let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "antigravity-gemini");
    assert_eq!(result["assignment"]["reason"], "outcome_tiebreak");
    let observed = &result["candidates"][0]["observed_outcomes"];
    assert_eq!(observed["n"], 200);
    assert_eq!(observed["quality_samples"], 20);
    assert_eq!(observed["acceptance_rate"].as_f64(), Some(1.0));
}

#[test]
fn pool_with_mostly_unknown_samples_is_unreliable_and_never_decides() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [60, 3, 0, 0, 0]),
            group("review", "antigravity", "gemini-4-neon", [20, 20, 0, 0, 0]),
        ],
    );
    let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "cursor-grok");
    assert_eq!(result["assignment"]["reason"], "best_fit");
    assert!(result.get("outcome_tiebreak").is_none());
}

#[test]
fn rejected_samples_count_against_the_acceptance_rate() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [20, 10, 0, 10, 0]),
            group("review", "antigravity", "gemini-4-neon", [20, 14, 6, 0, 0]),
        ],
    );
    let result = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&result), "antigravity-gemini");
    assert_eq!(result["outcome_tiebreak"]["from_acceptance_rate"].as_f64(), Some(0.5));
    assert_eq!(result["outcome_tiebreak"]["to_acceptance_rate"].as_f64(), Some(0.7));
}

#[test]
fn tie_break_recomputes_offload_reason_and_policy_for_the_new_primary() {
    let (_directory, store) = open_store();
    let economy_preferred = overview(vec![("claude", surge()), ("antigravity-gemini", surge()), ("cursor-grok", conserve())]);
    let before = route_for(&store, &economy_preferred, "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&before), "antigravity-gemini");
    assert!(before["offload_reason"].as_str().unwrap().contains("to 'antigravity-gemini'"));

    cache(
        &store,
        NOW,
        vec![
            group("review", "antigravity", "gemini-4-neon", [20, 8, 12, 0, 0]),
            group("review", "claudeagent", "claude-sonnet-5-6", [20, 18, 2, 0, 0]),
        ],
    );
    let after = route_for(&store, &economy_preferred, "review", None, &AssignmentFilters::default());
    assert_eq!(target_pool(&after), "claude");
    assert_eq!(after["assignment"]["reason"], "outcome_tiebreak");
    assert_eq!(after["offloaded_from"], "cursor-grok");
    let reason = after["offload_reason"].as_str().unwrap();
    assert!(reason.contains("to 'claude'"), "{reason}");
    assert!(!reason.contains("antigravity-gemini"), "{reason}");
    assert_eq!(after["recommended"]["pool_id"], "claude");
    assert_eq!(after["subagent_policy"], after["candidates"][0]["subagent_policy"]);
    assert_eq!(after["operating_mode"], after["candidates"][0]["operating_mode"]);
    assert_eq!(after["assignment"]["fallback"]["pool_id"], "antigravity-gemini");
}

fn spawn_hung_tabularium() -> (String, Receiver<SocketAddr>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming().flatten() {
            if let Ok(peer) = stream.peer_addr() {
                let _ = sender.send(peer);
            }
            held.push(stream);
        }
    });
    (base_url, receiver)
}

fn assert_tabularium_never_contacted(base_url: &str, connections: &Receiver<SocketAddr>) {
    let sentinel = TcpStream::connect(base_url.trim_start_matches("http://")).unwrap();
    let sentinel_address = sentinel.local_addr().unwrap();
    let first_seen = connections
        .recv_timeout(Duration::from_secs(10))
        .expect("hung Tabularium never accepted the sentinel connection");
    assert_eq!(first_seen, sentinel_address, "a foreground path contacted Tabularium from {first_seen}");
}

fn run_cli(arguments: &[&str], directory: &std::path::Path, tabularium_url: &str) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_annona"))
        .args(arguments)
        .env("ANNONA_DATA_DIR", directory)
        .env("ANNONA_T3_USERDATA", directory.join("t3"))
        .env("ANNONA_FORNAX_URL", "")
        .env("ANNONA_TABULARIUM_URL", tabularium_url)
        .env("TABULARIUM_TOKEN", SECRET_TOKEN)
        .env("ANNONA_CLAUDE_QUOTA_BIN", "annona-test-missing")
        .env("ANNONA_AGY_BIN", "annona-test-missing")
        .env("ANNONA_OPENCODE_BIN", "annona-test-missing")
        .env_remove("ANNONA_TOKEN")
        .env_remove("ANNONA_HOST")
        .output()
        .unwrap()
}

#[test]
fn hung_tabularium_never_slows_route_probe_or_anchor_paths() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let (base_url, connections) = spawn_hung_tabularium();
    let (directory, store) = open_store();
    let store = Arc::new(store);
    let config = config_for(directory.path(), &base_url);
    let context = McpContext::new(config.clone()).with_store(Arc::clone(&store));
    let started = std::time::Instant::now();

    let overview = annona::collectors::collect_overview(&config, &store, false).unwrap();
    assert!(overview["pools"].is_array());
    let routed = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(routed["assignment"]["decision"], "dispatch");

    call_tool(&context, &json!("annona_probe"), &json!({"provider": "antigravity"})).unwrap();
    call_tool(
        &context,
        &json!("annona_anchor"),
        &json!({"pool_id": "cursor-grok", "used_pct": 10.0, "resets_at": "2099-01-01T00:00:00Z"}),
    )
    .unwrap();
    call_tool(&context, &json!("annona_route"), &json!({"role": "review"})).unwrap();

    let plan_request = PlanRequest::from_value(&json!({"tasks": [{"key": "a", "role": "review"}]})).unwrap();
    let planned = plan_batch(&store, &all_surge(), &plan_request, NOW).unwrap();
    assert_eq!(planned["plan"].as_array().unwrap().len(), 1);

    let cli_directory = tempfile::tempdir().unwrap();
    for arguments in [
        vec!["status"],
        vec!["route", "--role", "review"],
        vec!["probe", "--provider", "antigravity"],
        vec!["anchor", "cursor-grok", "--used", "10", "--resets-at", "2099-01-01T00:00:00Z"],
    ] {
        let output = run_cli(&arguments, cli_directory.path(), &base_url);
        assert!(output.status.success(), "{arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SECRET_TOKEN));
    }

    assert!(started.elapsed() < Duration::from_secs(20), "foreground took {:?}", started.elapsed());
    assert_tabularium_never_contacted(&base_url, &connections);
}

fn short_fetch_timings() -> RefreshTimings {
    RefreshTimings {
        fetch: HttpTimeouts {
            connect: Duration::from_millis(150),
            read: Duration::from_millis(150),
            total: Duration::from_millis(300),
        },
        ..RefreshTimings::default()
    }
}

fn start_refresher_against_hung_tabularium() -> (Arc<Store>, Receiver<SocketAddr>, outcomes::OutcomeRefresher, tempfile::TempDir) {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let (base_url, connections) = spawn_hung_tabularium();
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&directory.path().join("annona.db")).unwrap());
    let config = config_for(directory.path(), &base_url);
    let started = std::time::Instant::now();
    let refresher = outcomes::OutcomeRefresher::start_with(
        config,
        Arc::clone(&store),
        Arc::new(outcomes::SystemClock::new()),
        short_fetch_timings(),
    )
    .unwrap();
    assert!(started.elapsed() < Duration::from_millis(500), "start blocked for {:?}", started.elapsed());
    connections.recv_timeout(Duration::from_secs(10)).expect("background fetch never connected");
    (store, connections, refresher, directory)
}

#[test]
fn background_refresher_fetches_off_the_foreground_thread_and_stop_joins_within_the_fetch_bound() {
    let (store, _connections, refresher, _directory) = start_refresher_against_hung_tabularium();
    let routed = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(routed["assignment"]["decision"], "dispatch");
    assert!(Arc::strong_count(&store) > 1, "refresher thread should still hold the store");

    let stopping = std::time::Instant::now();
    refresher.stop();
    assert!(stopping.elapsed() < Duration::from_secs(2), "stop blocked for {:?}", stopping.elapsed());
    assert_eq!(Arc::strong_count(&store), 1, "refresher thread still alive after stop returned");
    assert!(store.load_state(CACHE_KEY).unwrap().is_none());
    refresher.stop();
}

#[test]
fn dropping_the_refresher_joins_its_thread_before_returning() {
    let (store, _connections, refresher, _directory) = start_refresher_against_hung_tabularium();
    assert!(Arc::strong_count(&store) > 1, "refresher thread should still hold the store");

    let dropping = std::time::Instant::now();
    drop(refresher);
    assert!(dropping.elapsed() < Duration::from_secs(2), "drop blocked for {:?}", dropping.elapsed());
    assert_eq!(Arc::strong_count(&store), 1, "refresher thread still alive after drop returned");
    assert!(store.load_state(CACHE_KEY).unwrap().is_none());
}

#[test]
fn background_refresher_is_not_started_without_a_tabularium_url() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&directory.path().join("annona.db")).unwrap());
    let config = config_for(directory.path(), "");
    assert!(outcomes::OutcomeRefresher::start(config, store).is_none());
}

#[test]
fn background_refresher_fills_the_cache_that_routing_reads() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server = spawn_tabularium(200, json!({"since_days": 30, "groups": grok_vs_gemini(8, 18)}));
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&directory.path().join("annona.db")).unwrap());
    let config = config_for(directory.path(), &server.base_url);
    let before = route_for(&store, &all_surge(), "review", None, &AssignmentFilters::default());
    assert_eq!(before["assignment"]["reason"], "best_fit");

    let refresher = outcomes::OutcomeRefresher::start(config, Arc::clone(&store)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while store.load_state(CACHE_KEY).unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "cache never filled");
        std::thread::yield_now();
    }
    refresher.stop();
    let cached_at = store.load_state(CACHE_KEY).unwrap().unwrap().0;
    let request = RouteRequest { task_kind: "general", role: Some("review"), urgency: "normal", importance: None };
    let after = route_with_assignment_at(&store, &all_surge(), &request, &AssignmentFilters::default(), cached_at).unwrap();
    assert_eq!(after["assignment"]["reason"], "outcome_tiebreak");
}

struct ManualClock {
    wall: Mutex<f64>,
    monotonic: Mutex<Duration>,
}

impl ManualClock {
    fn new(wall: f64) -> Arc<Self> {
        Arc::new(Self { wall: Mutex::new(wall), monotonic: Mutex::new(Duration::ZERO) })
    }

    fn advance(&self, elapsed: Duration) {
        *self.wall.lock().unwrap() += elapsed.as_secs_f64();
        *self.monotonic.lock().unwrap() += elapsed;
    }

    fn step_wall_clock(&self, seconds: f64) {
        *self.wall.lock().unwrap() += seconds;
    }
}

impl Clock for ManualClock {
    fn wall_seconds(&self) -> f64 {
        *self.wall.lock().unwrap()
    }

    fn monotonic(&self) -> Duration {
        *self.monotonic.lock().unwrap()
    }
}

fn cycle_against(
    url: &str,
    directory: &std::path::Path,
    store: &Arc<Store>,
    clock: &Arc<ManualClock>,
) -> RefreshCycle {
    let clock_handle: Arc<dyn Clock> = clock.clone();
    RefreshCycle::new(config_for(directory, url), Arc::clone(store), clock_handle, RefreshTimings::default())
}

fn open_shared_store() -> (tempfile::TempDir, Arc<Store>) {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&directory.path().join("annona.db")).unwrap());
    (directory, store)
}

#[test]
fn retry_after_a_fast_failure_follows_the_monotonic_backoff_exactly() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server_error = spawn_tabularium(500, json!({}));
    let (directory, store) = open_shared_store();
    let clock = ManualClock::new(NOW);
    let mut cycle = cycle_against(&server_error.base_url, directory.path(), &store, &clock);
    let backoff = RefreshTimings::default().retry_backoff;
    let interval = RefreshTimings::default().check_interval;

    assert!(!cycle.run_once());
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 1);

    clock.advance(backoff - Duration::from_secs(1));
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 1, "retried before the backoff passed");

    clock.advance(Duration::from_secs(1));
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 2, "retry delayed past the backoff");
    assert!(interval * 4 <= backoff, "check interval {interval:?} is not clearly shorter than backoff {backoff:?}");
}

#[test]
fn backoff_ignores_wall_clock_steps_in_both_directions() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server_error = spawn_tabularium(500, json!({}));
    let (directory, store) = open_shared_store();
    let clock = ManualClock::new(NOW);
    let mut cycle = cycle_against(&server_error.base_url, directory.path(), &store, &clock);
    let backoff = RefreshTimings::default().retry_backoff;

    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 1);

    clock.step_wall_clock(-3.0 * HOUR);
    clock.advance(backoff);
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 2, "wall clock stepping back delayed the retry");

    clock.step_wall_clock(2.0 * HOUR);
    clock.advance(Duration::from_secs(10));
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 2, "wall clock stepping forward skipped the backoff");
}

#[test]
fn a_restarted_refresher_honours_the_persisted_attempt_on_the_monotonic_clock() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server_error = spawn_tabularium(500, json!({}));
    let (directory, store) = open_shared_store();
    let clock = ManualClock::new(NOW);
    store.save_state(ATTEMPT_KEY, NOW - 600.0, &json!({})).unwrap();
    let mut cycle = cycle_against(&server_error.base_url, directory.path(), &store, &clock);

    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 0);
    clock.advance(Duration::from_secs(299));
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 0);
    clock.advance(Duration::from_secs(1));
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 1);
}

#[test]
fn a_restarted_refresher_seeds_from_its_own_configured_backoff() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server_error = spawn_tabularium(500, json!({}));
    let (directory, store) = open_shared_store();
    let clock = ManualClock::new(NOW);
    store.save_state(ATTEMPT_KEY, NOW - 1000.0, &json!({})).unwrap();
    let clock_handle: Arc<dyn Clock> = clock.clone();
    let timings = RefreshTimings { retry_backoff: Duration::from_secs(1800), ..RefreshTimings::default() };
    let mut cycle =
        RefreshCycle::new(config_for(directory.path(), &server_error.base_url), Arc::clone(&store), clock_handle, timings);

    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 0);
    clock.advance(Duration::from_secs(799));
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 0);
    clock.advance(Duration::from_secs(1));
    cycle.run_once();
    assert_eq!(server_error.requests.load(Ordering::SeqCst), 1);
}

#[test]
fn successful_refresh_is_not_repeated_while_the_cache_is_fresh() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server = spawn_tabularium(200, json!({"since_days": 30, "groups": grok_vs_gemini(8, 18)}));
    let (directory, store) = open_shared_store();
    let clock = ManualClock::new(NOW);
    let mut cycle = cycle_against(&server.base_url, directory.path(), &store, &clock);

    assert!(cycle.run_once());
    clock.advance(Duration::from_secs(5 * 3600));
    assert!(!cycle.run_once());
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    clock.advance(Duration::from_secs(3600 + 1));
    assert!(cycle.run_once());
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
}

#[test]
fn cache_that_cannot_be_parsed_counts_as_stale_even_with_a_recent_timestamp() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server = spawn_tabularium(200, json!({"since_days": 30, "groups": grok_vs_gemini(8, 18)}));
    let (directory, store) = open_store();
    let config = config_for(directory.path(), &server.base_url);

    store.save_state(CACHE_KEY, NOW, &json!({"unexpected": true})).unwrap();
    assert!(outcomes::load_cached(&store, NOW).is_none());
    assert!(outcomes::refresh_if_stale(&config, &store, NOW + 60.0));
    assert_eq!(server.requests.load(Ordering::SeqCst), 1);
    assert!(outcomes::load_cached(&store, NOW + 60.0).is_some());

    let connection = rusqlite::Connection::open(directory.path().join("annona.db")).unwrap();
    connection
        .execute("update latest_state set payload_json = '{not json', ts = ? where key = ?", rusqlite::params![NOW + 120.0, CACHE_KEY])
        .unwrap();
    drop(connection);
    assert!(outcomes::load_cached(&store, NOW + 120.0).is_none());
    assert!(outcomes::refresh_if_stale(&config, &store, NOW + 120.0 + outcomes::RETRY_BACKOFF_SECONDS));
    assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    assert!(outcomes::load_cached(&store, NOW + 1200.0).is_some());
}

#[test]
fn refresh_cycle_replaces_an_unparseable_cache_without_waiting_six_hours() {
    std::env::set_var("TABULARIUM_TOKEN", SECRET_TOKEN);
    let server = spawn_tabularium(200, json!({"since_days": 30, "groups": grok_vs_gemini(8, 18)}));
    let (directory, store) = open_shared_store();
    let clock = ManualClock::new(NOW);
    store.save_state(CACHE_KEY, NOW, &json!({"groups": "oops"})).unwrap();
    let mut cycle = cycle_against(&server.base_url, directory.path(), &store, &clock);

    assert!(cycle.run_once());
    assert!(outcomes::load_cached(&store, NOW).is_some());
}

#[test]
fn tie_break_never_promotes_a_pool_outside_allowed_models() {
    let (_directory, store) = open_store();
    cache(
        &store,
        NOW,
        vec![
            group("review", "cursor", "grok-4.7", [30, 6, 24, 0, 0]),
            group("review", "antigravity", "gemini-4-neon", [30, 30, 0, 0, 0]),
            group("review", "claudeagent", "claude-sonnet-5-6", [30, 24, 6, 0, 0]),
            group("review", "antigravity", "claude-opus-5-5", [30, 30, 0, 0, 0]),
            group("thermos", "cursor", "grok-4.7", [30, 30, 0, 0, 0]),
            group("thermos", "antigravity", "gemini-4-neon", [30, 30, 0, 0, 0]),
            group("thermos", "claudeagent", "claude-opus-5-6", [30, 3, 27, 0, 0]),
            group("thermos", "antigravity", "claude-opus-5-5", [30, 3, 27, 0, 0]),
        ],
    );
    let only_grok_and_sonnet = ["grok-4.7".to_string(), "claude-sonnet-5-6".to_string(), "claude-sonnet-5-5".to_string()];
    let restricted = AssignmentFilters { available_models: Some(&only_grok_and_sonnet), ..AssignmentFilters::default() };
    let result = route_for(&store, &all_surge(), "review", Some("normal"), &restricted);
    let pools: Vec<&str> = result["candidates"].as_array().unwrap().iter().map(|c| c["pool_id"].as_str().unwrap()).collect();
    assert!(!pools.contains(&"antigravity-gemini"), "{pools:?}");
    assert!(pools.contains(&"antigravity-3p"), "{pools:?}");
    assert_ne!(target_pool(&result), "antigravity-3p");
    assert_eq!(target_pool(&result), "claude");
    assert_eq!(result["assignment"]["reason"], "outcome_tiebreak");
    assert_eq!(result["outcome_tiebreak"]["to_pool"], "claude");

    let only_grok = ["grok-4.7".to_string()];
    let single = AssignmentFilters { available_models: Some(&only_grok), ..AssignmentFilters::default() };
    let pinned = route_for(&store, &all_surge(), "review", Some("normal"), &single);
    assert_eq!(target_pool(&pinned), "cursor-grok");
    assert_ne!(pinned["assignment"]["reason"], "outcome_tiebreak");
    assert!(pinned.get("outcome_tiebreak").is_none());

    let role_only = AssignmentFilters { require_independent_review: Some(false), ..AssignmentFilters::default() };
    let high = route_for(&store, &all_surge(), "thermos", Some("high"), &role_only);
    let high_pools: Vec<&str> = high["candidates"].as_array().unwrap().iter().map(|c| c["pool_id"].as_str().unwrap()).collect();
    assert!(!high_pools.contains(&"cursor-grok") && !high_pools.contains(&"antigravity-gemini"), "{high_pools:?}");
    assert!(high.get("outcome_tiebreak").is_none());
    assert_ne!(high["assignment"]["reason"], "outcome_tiebreak");
}
