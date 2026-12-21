mod support;

use std::sync::{Arc, Barrier};

use annona::pacing::{apply_cross_provider_offload, evaluate_pool_pacing, PacingInput};
use annona::plan::{plan_batch, run_reserve, PlanRequest};
use annona::reservation::{
    ReservationEvent, ReservationState, CONFLICT_KIND, NOT_FOUND_KIND, RESERVATION_TTL_SECONDS,
};
use annona::mcp::{handle_request, McpContext};
use annona::store::Store;
use serde_json::{json, Value};
use support::{request, scenario_collector, start_server, test_config};

const NOW: f64 = 1_800_000_000.0;
const HOUR: f64 = 3600.0;
const GEMINI_ONLY: [&str; 1] = ["gemini-4-neon"];

fn surge_pacing() -> Value {
    evaluate_pool_pacing(&PacingInput {
        used_pct: Some(37.0),
        resets_at: Some(NOW + 10.0 * HOUR),
        five_hour_used_pct: Some(5.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    })
}

fn conserve_pacing() -> Value {
    evaluate_pool_pacing(&PacingInput {
        used_pct: Some(89.0),
        resets_at: Some(NOW + 20.0 * HOUR),
        five_hour_used_pct: Some(20.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    })
}

fn pool_entry(pool_id: &str, provider: &str, model: &str, pacing: &Value) -> Value {
    json!({
        "pool_id": pool_id,
        "label": pool_id,
        "provider": provider,
        "models": [model],
        "pacing": pacing,
    })
}

fn overview_with(claude_pacing: Value) -> Value {
    let surge = surge_pacing();
    let mut pools = vec![
        pool_entry("claude", "claude", "claude-sonnet-5-6", &claude_pacing),
        pool_entry("antigravity-3p", "antigravity", "claude-opus-5-5", &surge),
        pool_entry("antigravity-gemini", "antigravity", "gemini-4-neon", &surge),
        pool_entry("cursor-grok", "cursor", "grok-4.7", &surge),
    ];
    apply_cross_provider_offload(&mut pools);
    json!({"version": annona::VERSION, "ts": NOW, "pools": pools})
}

fn all_surge() -> Value {
    overview_with(surge_pacing())
}

fn open_store() -> (tempfile::TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("annona.db")).unwrap();
    (directory, store)
}

fn research_task(key: &str, importance: &str) -> Value {
    json!({"key": key, "role": "research", "importance": importance})
}

fn gemini_request(tasks: Vec<Value>) -> PlanRequest {
    PlanRequest::from_value(&json!({"tasks": tasks, "available_models": GEMINI_ONLY})).unwrap()
}

fn plan(store: &Store, overview: &Value, request: &PlanRequest, now: f64) -> Value {
    plan_batch(store, overview, request, now).unwrap()
}

fn decisions(result: &Value) -> Vec<String> {
    result["plan"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["decision"].as_str().unwrap().to_string())
        .collect()
}

fn route_id(entry: &Value) -> String {
    entry["assignment"]["route_id"].as_str().unwrap().to_string()
}

fn five_normal_research_tasks() -> Vec<Value> {
    (1..=5).map(|index| research_task(&format!("t{index}"), "normal")).collect()
}

#[test]
fn five_tasks_for_a_pool_with_limit_three_start_three_and_combine_the_routine_rest() {
    let (_directory, store) = open_store();
    let result = plan(&store, &all_surge(), &gemini_request(five_normal_research_tasks()), NOW);
    assert_eq!(decisions(&result), ["start_now", "start_now", "start_now", "combine", "combine"]);
    let entries = result["plan"].as_array().unwrap();
    for entry in &entries[..3] {
        assert_eq!(entry["assignment"]["decision"], "dispatch");
        assert_eq!(entry["assignment"]["target"]["pool_id"], "antigravity-gemini");
        assert_eq!(entry["reservation_expires_at"], NOW + RESERVATION_TTL_SECONDS);
        assert!(entry.get("combine_with").is_none());
        let stored = store.find_reservation(&route_id(entry)).unwrap().expect("reserved");
        assert_eq!(stored.state, ReservationState::Planned);
        assert_eq!(stored.owner_task_id.as_deref(), Some(entry["key"].as_str().unwrap()));
    }
    for entry in &entries[3..] {
        assert_eq!(entry["combine_with"], "t1");
        assert_eq!(entry["reason"], "pool_limit");
        assert!(entry.get("reservation_expires_at").is_none());
        assert!(store.find_reservation(&route_id(entry)).unwrap().is_none());
    }
    assert_eq!(result["active_counts"]["antigravity-gemini"], 3);
    assert_eq!(result["limits"]["antigravity-gemini"], 3);
}

#[test]
fn elevated_importance_beyond_the_limit_queues_instead_of_combining() {
    let (_directory, store) = open_store();
    let tasks = vec![
        research_task("a", "normal"),
        research_task("b", "normal"),
        research_task("c", "normal"),
        research_task("urgent", "high"),
        research_task("routine", "normal"),
    ];
    let result = plan(&store, &all_surge(), &gemini_request(tasks), NOW);
    assert_eq!(decisions(&result), ["start_now", "start_now", "start_now", "queue", "combine"]);
    assert_eq!(result["plan"][3]["reason"], "pool_limit");
}

#[test]
fn queued_task_without_an_earlier_same_role_task_in_the_batch_queues() {
    let (_directory, store) = open_store();
    plan(&store, &all_surge(), &gemini_request(five_normal_research_tasks()[..3].to_vec()), NOW);
    let result = plan(&store, &all_surge(), &gemini_request(vec![research_task("late", "normal")]), NOW);
    assert_eq!(decisions(&result), ["queue"]);
}

#[test]
fn second_plan_call_sees_the_first_plans_reservations() {
    let (_directory, store) = open_store();
    let first = plan(
        &store,
        &all_surge(),
        &gemini_request(vec![research_task("a", "high"), research_task("b", "high")]),
        NOW,
    );
    assert_eq!(decisions(&first), ["start_now", "start_now"]);
    let second = plan(
        &store,
        &all_surge(),
        &gemini_request(vec![research_task("c", "high"), research_task("d", "high")]),
        NOW + 5.0,
    );
    assert_eq!(decisions(&second), ["start_now", "queue"]);
    assert_eq!(second["active_counts"]["antigravity-gemini"], 3);
}

#[test]
fn release_frees_a_slot() {
    let (_directory, store) = open_store();
    let full = plan(
        &store,
        &all_surge(),
        &gemini_request((1..=3).map(|index| research_task(&format!("t{index}"), "high")).collect()),
        NOW,
    );
    let blocked = plan(&store, &all_surge(), &gemini_request(vec![research_task("next", "high")]), NOW);
    assert_eq!(decisions(&blocked), ["queue"]);
    let released = store
        .apply_reservation_event(&route_id(&full["plan"][1]), ReservationEvent::Release, NOW + 10.0)
        .unwrap();
    assert_eq!(released.state, ReservationState::Released);
    let retried = plan(&store, &all_surge(), &gemini_request(vec![research_task("next", "high")]), NOW + 11.0);
    assert_eq!(decisions(&retried), ["start_now"]);
}

#[test]
fn expired_reservation_frees_a_slot_and_heartbeat_keeps_one_alive() {
    let (_directory, store) = open_store();
    let full = plan(
        &store,
        &all_surge(),
        &gemini_request((1..=3).map(|index| research_task(&format!("t{index}"), "high")).collect()),
        NOW,
    );
    let kept = route_id(&full["plan"][0]);
    let heartbeat_at = NOW + 1000.0;
    let renewed = store.apply_reservation_event(&kept, ReservationEvent::Heartbeat, heartbeat_at).unwrap();
    assert_eq!(renewed.expires_at, heartbeat_at + RESERVATION_TTL_SECONDS);

    let before_expiry = plan(
        &store,
        &all_surge(),
        &gemini_request(vec![research_task("early", "high")]),
        NOW + RESERVATION_TTL_SECONDS - 1.0,
    );
    assert_eq!(decisions(&before_expiry), ["queue"]);

    let after_expiry = plan(
        &store,
        &all_surge(),
        &gemini_request(vec![research_task("x", "high"), research_task("y", "high"), research_task("z", "high")]),
        NOW + RESERVATION_TTL_SECONDS,
    );
    assert_eq!(decisions(&after_expiry), ["start_now", "start_now", "queue"]);
    assert_eq!(store.find_reservation(&kept).unwrap().unwrap().state, ReservationState::Planned);
    let expired = store.find_reservation(&route_id(&full["plan"][1])).unwrap().unwrap();
    assert_eq!(expired.state, ReservationState::Expired);
}

#[test]
fn routing_a_task_also_sweeps_expired_reservations() {
    let (_directory, store) = open_store();
    let planned = plan(&store, &all_surge(), &gemini_request(vec![research_task("a", "high")]), NOW);
    let id = route_id(&planned["plan"][0]);
    annona::assignment::route_with_assignment_at(
        &store,
        &all_surge(),
        &annona::pacing::RouteRequest { task_kind: "general", role: Some("feature"), urgency: "normal", importance: None },
        &annona::assignment::AssignmentFilters::default(),
        NOW + RESERVATION_TTL_SECONDS + 1.0,
    )
    .unwrap();
    assert_eq!(store.find_reservation(&id).unwrap().unwrap().state, ReservationState::Expired);
}

#[test]
fn concurrent_plans_on_one_database_never_exceed_the_limit() {
    for round in 0..5 {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("annona.db");
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|worker| {
                let store = Store::open(&database).unwrap();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let tasks: Vec<Value> = (0..4)
                        .map(|index| research_task(&format!("w{worker}-{index}"), "high"))
                        .collect();
                    barrier.wait();
                    let result = plan_batch(&store, &all_surge(), &gemini_request(tasks), NOW).unwrap();
                    decisions(&result).iter().filter(|decision| *decision == "start_now").count()
                })
            })
            .collect();
        let started: usize = workers.into_iter().map(|worker| worker.join().unwrap()).sum();
        assert_eq!(started, 3, "round {round}");
        let store = Store::open(&database).unwrap();
        let blocked = plan(&store, &all_surge(), &gemini_request(vec![research_task("extra", "high")]), NOW);
        assert_eq!(blocked["active_counts"]["antigravity-gemini"], 3, "round {round}");
        assert_eq!(decisions(&blocked), ["queue"], "round {round}");
    }
}

fn build_task(key: &str, host: &str) -> Value {
    json!({"key": key, "role": "feature", "importance": "high", "resource_class": "heavy_build", "host": host})
}

#[test]
fn second_heavy_build_on_the_same_host_queues_until_the_first_is_released() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({"tasks": [
        build_task("first", "build-host"),
        build_task("second", "build-host"),
        build_task("elsewhere", "other-host"),
    ]}))
    .unwrap();
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "queue", "start_now"]);
    assert_eq!(result["plan"][1]["reason"], "host_heavy_build_limit");
    assert_eq!(result["heavy_builds"]["active_by_host"]["build-host"], 1);

    let later = PlanRequest::from_value(&json!({"tasks": [build_task("later", "build-host")]})).unwrap();
    assert_eq!(decisions(&plan(&store, &all_surge(), &later, NOW + 1.0)), ["queue"]);
    store
        .apply_reservation_event(&route_id(&result["plan"][0]), ReservationEvent::Release, NOW + 2.0)
        .unwrap();
    assert_eq!(decisions(&plan(&store, &all_surge(), &later, NOW + 3.0)), ["start_now"]);
}

#[test]
fn heavy_builds_never_combine_and_subagents_do_not_count_against_the_host_limit() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({"tasks": [
        {"key": "agent", "role": "feature", "importance": "high"},
        build_task("build", DEFAULT_LOCAL_HOST),
        {"key": "agent-two", "role": "feature", "importance": "high"},
    ]}))
    .unwrap();
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "start_now", "start_now"]);
}

const DEFAULT_LOCAL_HOST: &str = "local";

#[test]
fn mode_capped_pool_uses_its_max_subagents_as_limit() {
    let (_directory, store) = open_store();
    let capped = conserve_pacing();
    let cap = capped["max_subagents"].as_i64().expect("conserve caps subagents");
    let mut pools = vec![
        pool_entry("claude", "claude", "claude-sonnet-5-6", &capped),
        pool_entry("antigravity-3p", "antigravity", "claude-opus-5-5", &capped),
        pool_entry("antigravity-gemini", "antigravity", "gemini-4-neon", &capped),
        pool_entry("cursor-grok", "cursor", "grok-4.7", &capped),
    ];
    apply_cross_provider_offload(&mut pools);
    let overview = json!({"version": annona::VERSION, "ts": NOW, "pools": pools});
    let tasks: Vec<Value> = (0..cap + 2)
        .map(|index| json!({"key": format!("c{index}"), "role": "bug-fix"}))
        .collect();
    let result = plan(&store, &overview, &PlanRequest::from_value(&json!({"tasks": tasks})).unwrap(), NOW);
    let chosen_pool = result["plan"][0]["assignment"]["target"]["pool_id"].as_str().unwrap();
    assert_eq!(result["limits"][chosen_pool], cap);
    let started = decisions(&result).iter().filter(|decision| *decision == "start_now").count() as i64;
    assert_eq!(started, cap, "{result}");
    assert_eq!(result["active_counts"][chosen_pool], cap);
}

#[test]
fn unavailable_assignment_queues_without_a_reservation() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({
        "tasks": [{"key": "nothing", "role": "feature"}],
        "available_models": [],
    }))
    .unwrap();
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["queue"]);
    assert_eq!(result["plan"][0]["reason"], "assignment_unavailable");
    assert_eq!(result["plan"][0]["assignment"]["decision"], "unavailable");
    assert!(store.find_reservation(&route_id(&result["plan"][0])).unwrap().is_none());
    assert!(store.load_route_decision(&route_id(&result["plan"][0])).unwrap().is_some());
}

#[test]
fn confirm_and_release_are_idempotent_and_unknown_ids_fail_clearly() {
    let (_directory, store) = open_store();
    let planned = plan(&store, &all_surge(), &gemini_request(vec![research_task("a", "high")]), NOW);
    let id = route_id(&planned["plan"][0]);
    let reserve = |action: &str, now: f64| run_reserve(&store, &json!({"action": action, "assignment_id": id}), now);

    let confirmed = reserve("confirm", NOW + 1.0).unwrap();
    assert_eq!(confirmed["state"], "active");
    assert_eq!(confirmed["expires_at"], NOW + 1.0 + RESERVATION_TTL_SECONDS);
    let confirmed_again = reserve("confirm", NOW + 2.0).unwrap();
    assert_eq!(confirmed_again["state"], "active");
    let heartbeat = reserve("heartbeat", NOW + 3.0).unwrap();
    assert_eq!(heartbeat["state"], "active");
    assert_eq!(heartbeat["heartbeat_at"], NOW + 3.0);

    let released = reserve("release", NOW + 4.0).unwrap();
    assert_eq!(released["state"], "released");
    let released_again = reserve("release", NOW + 5.0).unwrap();
    assert_eq!(released_again, released);

    let after_release = reserve("confirm", NOW + 6.0).unwrap_err();
    assert_eq!(after_release.kind, CONFLICT_KIND);
    assert_eq!(reserve("heartbeat", NOW + 6.0).unwrap_err().kind, CONFLICT_KIND);

    let unknown = run_reserve(&store, &json!({"action": "confirm", "assignment_id": "rt_missing"}), NOW).unwrap_err();
    assert_eq!(unknown.kind, NOT_FOUND_KIND);
    assert!(unknown.message.contains("rt_missing"));
}

#[test]
fn confirming_after_the_ttl_reports_the_expired_reservation() {
    let (_directory, store) = open_store();
    let planned = plan(&store, &all_surge(), &gemini_request(vec![research_task("a", "high")]), NOW);
    let id = route_id(&planned["plan"][0]);
    let late = run_reserve(
        &store,
        &json!({"action": "confirm", "assignment_id": id}),
        NOW + RESERVATION_TTL_SECONDS + 1.0,
    )
    .unwrap_err();
    assert_eq!(late.kind, CONFLICT_KIND);
    assert!(late.message.contains("expired"), "{}", late.message);
    let release = run_reserve(
        &store,
        &json!({"action": "release", "assignment_id": id}),
        NOW + RESERVATION_TTL_SECONDS + 2.0,
    )
    .unwrap();
    assert_eq!(release["state"], "expired");
}

#[test]
fn malformed_plan_input_is_rejected() {
    let bad_inputs = [
        json!({}),
        json!({"tasks": []}),
        json!({"tasks": "x"}),
        json!({"tasks": [{"role": "feature"}]}),
        json!({"tasks": [{"key": "a"}, {"key": "a"}]}),
        json!({"tasks": [{"key": "a", "role": "wizard"}]}),
        json!({"tasks": [{"key": "a", "importance": "urgent"}]}),
        json!({"tasks": [{"key": "a", "resource_class": "gpu"}]}),
        json!({"tasks": [{"key": "a", "color": "red"}]}),
        json!({"tasks": [{"key": "a"}], "available_models": "claude"}),
        json!({"tasks": [{"key": "a"}], "extra": true}),
    ];
    for input in bad_inputs {
        assert!(PlanRequest::from_value(&input).is_err(), "{input}");
    }
}

fn mcp_context() -> (tempfile::TempDir, McpContext, Arc<Store>) {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let context = McpContext::new(config)
        .with_store(Arc::clone(&store))
        .with_collector(scenario_collector(["surge", "surge", "surge", "surge"]));
    (directory, context, store)
}

fn call_tool(context: &McpContext, name: &str, arguments: Value) -> Value {
    handle_request(
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
        context,
    )
    .unwrap()
}

fn tool_payload(response: &Value) -> Value {
    assert_ne!(response["result"]["isError"], true, "{response}");
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn mcp_plan_and_reserve_work_directly_on_the_database() {
    let (_directory, context, store) = mcp_context();
    let planned = tool_payload(&call_tool(
        &context,
        "annona_plan",
        json!({
            "tasks": [
                {"key": "one", "role": "research", "importance": "high"},
                {"key": "two", "role": "research", "importance": "high"},
                {"key": "three", "role": "research", "importance": "high"},
                {"key": "four", "role": "research", "importance": "high"}
            ],
            "available_models": ["gemini-4-neon"]
        }),
    ));
    assert_eq!(decisions(&planned), ["start_now", "start_now", "start_now", "queue"]);
    let id = route_id(&planned["plan"][0]);
    let confirmed = tool_payload(&call_tool(&context, "annona_reserve", json!({"action": "confirm", "assignment_id": id})));
    assert_eq!(confirmed["state"], "active");
    assert_eq!(confirmed["owner_task_id"], "one");
    assert_eq!(store.find_reservation(&id).unwrap().unwrap().state, ReservationState::Active);
    let released = tool_payload(&call_tool(&context, "annona_reserve", json!({"action": "release", "assignment_id": id})));
    assert_eq!(released["state"], "released");

    let unknown = call_tool(&context, "annona_reserve", json!({"action": "confirm", "assignment_id": "rt_nope"}));
    assert_eq!(unknown["result"]["isError"], true);
    assert!(unknown["result"]["content"][0]["text"].as_str().unwrap().contains("rt_nope"));
}

#[test]
fn mcp_rejects_malformed_plan_and_reserve_arguments() {
    let (_directory, context, _store) = mcp_context();
    for (name, arguments) in [
        ("annona_plan", json!({})),
        ("annona_plan", json!({"tasks": []})),
        ("annona_plan", json!({"tasks": [{"key": "a", "role": "wizard"}]})),
        ("annona_plan", json!({"tasks": [{"key": "a"}], "extra": 1})),
        ("annona_reserve", json!({"action": "confirm"})),
        ("annona_reserve", json!({"action": "destroy", "assignment_id": "x"})),
        ("annona_reserve", json!({"action": "confirm", "assignment_id": ""})),
    ] {
        let response = call_tool(&context, name, arguments.clone());
        assert_eq!(response["result"]["isError"], true, "{name} {arguments}");
    }
}

#[test]
fn daemon_endpoints_plan_and_reserve_with_clear_status_codes() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(
        test_config(directory.path()),
        scenario_collector(["surge", "surge", "surge", "surge"]),
        "secret-tok",
        None,
    );
    let headers = vec![("Authorization", "Bearer secret-tok"), ("Content-Type", "application/json")];
    let body = json!({
        "tasks": [{"key": "a", "role": "research", "importance": "high"}],
        "available_models": ["gemini-4-neon"]
    })
    .to_string();
    let planned = request(server.address, "POST", "/api/plan", &headers, Some(&body));
    assert_eq!(planned.status, 200, "{}", planned.body);
    let planned_body = planned.json();
    assert_eq!(planned_body["plan"][0]["decision"], "start_now");
    let id = route_id(&planned_body["plan"][0]);
    assert!(server.store.find_reservation(&id).unwrap().is_some());

    let confirm = json!({"action": "confirm", "assignment_id": id}).to_string();
    let confirmed = request(server.address, "POST", "/api/reserve", &headers, Some(&confirm));
    assert_eq!(confirmed.status, 200);
    assert_eq!(confirmed.json()["state"], "active");
    let release = json!({"action": "release", "assignment_id": id}).to_string();
    assert_eq!(request(server.address, "POST", "/api/reserve", &headers, Some(&release)).status, 200);
    assert_eq!(request(server.address, "POST", "/api/reserve", &headers, Some(&confirm)).status, 409);
    let unknown = json!({"action": "confirm", "assignment_id": "rt_missing"}).to_string();
    assert_eq!(request(server.address, "POST", "/api/reserve", &headers, Some(&unknown)).status, 404);
    let invalid = json!({"tasks": []}).to_string();
    assert_eq!(request(server.address, "POST", "/api/plan", &headers, Some(&invalid)).status, 400);
    assert_eq!(request(server.address, "POST", "/api/plan", &[], Some(&body)).status, 401);
}

fn stored_state(store: &Store, assignment_id: &str) -> ReservationState {
    store.find_reservation(assignment_id).unwrap().expect("reservation row").state
}

fn all_cooling_down() -> Value {
    let cooling = evaluate_pool_pacing(&PacingInput {
        used_pct: Some(40.0),
        resets_at: Some(NOW + 12.0 * HOUR),
        five_hour_used_pct: Some(95.0),
        five_hour_resets_at: Some(NOW + 600.0),
        now_ts: Some(NOW),
        ..PacingInput::default()
    });
    let mut pools = vec![
        pool_entry("claude", "claude", "claude-sonnet-5-6", &cooling),
        pool_entry("antigravity-3p", "antigravity", "claude-opus-5-5", &cooling),
        pool_entry("antigravity-gemini", "antigravity", "gemini-4-neon", &cooling),
        pool_entry("cursor-grok", "cursor", "grok-4.7", &cooling),
    ];
    apply_cross_provider_offload(&mut pools);
    json!({"version": annona::VERSION, "ts": NOW, "pools": pools})
}

fn heavy_build_on(key: &str, host: &str, importance: &str) -> Value {
    json!({"key": key, "role": "research", "importance": importance, "resource_class": "heavy_build", "host": host})
}

#[test]
fn rejected_confirm_on_an_expired_reservation_still_commits_the_expiry() {
    let (_directory, store) = open_store();
    let planned = plan(&store, &all_surge(), &gemini_request(vec![research_task("a", "high")]), NOW);
    let id = route_id(&planned["plan"][0]);
    let late = NOW + RESERVATION_TTL_SECONDS + 1.0;
    let rejected = run_reserve(&store, &json!({"action": "confirm", "assignment_id": id}), late).unwrap_err();
    assert_eq!(rejected.kind, CONFLICT_KIND);
    assert_eq!(stored_state(&store, &id), ReservationState::Expired);
}

#[test]
fn unknown_id_lookup_still_commits_the_expiry_sweep_of_other_reservations() {
    let (_directory, store) = open_store();
    let planned = plan(&store, &all_surge(), &gemini_request(vec![research_task("a", "high")]), NOW);
    let id = route_id(&planned["plan"][0]);
    let late = NOW + RESERVATION_TTL_SECONDS + 1.0;
    let missing = run_reserve(&store, &json!({"action": "heartbeat", "assignment_id": "rt_missing"}), late).unwrap_err();
    assert_eq!(missing.kind, NOT_FOUND_KIND);
    assert_eq!(stored_state(&store, &id), ReservationState::Expired);
}

#[test]
fn rejected_confirm_after_release_leaves_the_released_row_untouched() {
    let (_directory, store) = open_store();
    let planned = plan(&store, &all_surge(), &gemini_request(vec![research_task("a", "high")]), NOW);
    let id = route_id(&planned["plan"][0]);
    run_reserve(&store, &json!({"action": "release", "assignment_id": id}), NOW + 1.0).unwrap();
    let before = store.find_reservation(&id).unwrap().unwrap();
    let rejected = run_reserve(&store, &json!({"action": "confirm", "assignment_id": id}), NOW + 2.0).unwrap_err();
    assert_eq!(rejected.kind, CONFLICT_KIND);
    assert_eq!(store.find_reservation(&id).unwrap().unwrap(), before);
}

#[test]
fn host_names_match_regardless_of_case_and_surrounding_spaces() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({"tasks": [
        build_task("first", "usa-vps"),
        build_task("second", " USA-VPS "),
        build_task("third", "Usa-Vps"),
    ]}))
    .unwrap();
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "queue", "queue"]);
    assert_eq!(result["heavy_builds"]["active_by_host"]["usa-vps"], 1);
    assert_eq!(store.find_reservation(&route_id(&result["plan"][0])).unwrap().unwrap().host, "usa-vps");
}

#[test]
fn omitted_blank_and_capitalised_local_host_are_one_host() {
    let (_directory, store) = open_store();
    let omitted = json!({"key": "omitted", "role": "feature", "importance": "high", "resource_class": "heavy_build"});
    let request = PlanRequest::from_value(&json!({"tasks": [
        omitted,
        build_task("capitalised", "Local"),
        build_task("blank", "   "),
    ]}))
    .unwrap();
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "queue", "queue"]);
    assert_eq!(result["heavy_builds"]["active_by_host"]["local"], 1);
    assert_eq!(store.find_reservation(&route_id(&result["plan"][0])).unwrap().unwrap().host, "local");
}

#[test]
fn heavy_build_never_combines_even_when_routine_and_the_pool_is_capped() {
    let (_directory, store) = open_store();
    let request = gemini_request(vec![
        research_task("a", "normal"),
        research_task("b", "normal"),
        research_task("c", "normal"),
        heavy_build_on("build", "build-host", "normal"),
    ]);
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "start_now", "start_now", "queue"]);
    assert_eq!(result["plan"][3]["reason"], "pool_limit");
    assert!(result["plan"][3].get("combine_with").is_none());
}

#[test]
fn heavy_builds_count_against_the_pool_limit() {
    let (_directory, store) = open_store();
    let request = gemini_request(vec![
        heavy_build_on("build-one", "host-one", "high"),
        heavy_build_on("build-two", "host-two", "high"),
        heavy_build_on("build-three", "host-three", "high"),
        research_task("agent", "high"),
        heavy_build_on("build-four", "host-four", "high"),
    ]);
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "start_now", "start_now", "queue", "queue"]);
    assert_eq!(result["plan"][3]["reason"], "pool_limit");
    assert_eq!(result["plan"][4]["reason"], "pool_limit");
    assert_eq!(result["active_counts"]["antigravity-gemini"], 3);
}

#[test]
fn task_queued_by_the_host_limit_does_not_hold_a_pool_slot() {
    let (_directory, store) = open_store();
    let request = gemini_request(vec![
        heavy_build_on("build-one", "shared-host", "high"),
        heavy_build_on("build-two", "shared-host", "high"),
        research_task("agent-one", "high"),
        research_task("agent-two", "high"),
        research_task("agent-three", "high"),
    ]);
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "queue", "start_now", "start_now", "queue"]);
    assert_eq!(result["plan"][1]["reason"], "host_heavy_build_limit");
    assert_eq!(result["plan"][4]["reason"], "pool_limit");
    assert_eq!(result["active_counts"]["antigravity-gemini"], 3);
    assert!(store.find_reservation(&route_id(&result["plan"][1])).unwrap().is_none());
}

#[test]
fn assignment_wait_queues_without_a_reservation() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({"tasks": [{"key": "held", "role": "feature"}]})).unwrap();
    let result = plan(&store, &all_cooling_down(), &request, NOW);
    assert_eq!(result["plan"][0]["assignment"]["decision"], "wait");
    assert_eq!(decisions(&result), ["queue"]);
    assert_eq!(result["plan"][0]["reason"], "assignment_wait");
    assert!(result["plan"][0].get("reservation_expires_at").is_none());
    assert!(store.find_reservation(&route_id(&result["plan"][0])).unwrap().is_none());
    assert_eq!(result["active_counts"]["antigravity-gemini"], 0);
}

#[test]
fn unsupported_author_family_rejects_the_whole_plan_without_reserving() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({"tasks": [
        {"key": "good", "role": "research", "importance": "high"},
        {"key": "bad", "role": "research", "author_family": "claud"},
    ]}));
    let error = match request {
        Ok(request) => plan_batch(&store, &all_surge(), &request, NOW).unwrap_err(),
        Err(error) => error,
    };
    assert_eq!(error.kind, "ValueError");
    assert!(error.message.contains("author_family"));
    let all_slots_free = gemini_request(vec![
        research_task("x", "high"),
        research_task("y", "high"),
        research_task("z", "high"),
    ]);
    assert_eq!(decisions(&plan(&store, &all_surge(), &all_slots_free, NOW)), ["start_now", "start_now", "start_now"]);
}

fn maximal_valid_plan_body() -> String {
    let tasks: Vec<Value> = (0..50)
        .map(|index| {
            json!({
                "key": format!("{index:02}{}", "k".repeat(98)),
                "role": "strongest-judgment",
                "importance": "critical",
                "task_kind": "architecture",
                "author_family": "claude",
                "resource_class": "heavy_build",
                "host": format!("{index:02}{}", "h".repeat(98)),
            })
        })
        .collect();
    json!({"tasks": tasks, "available_models": ["gemini-4-neon", "grok-4.7"]}).to_string()
}

#[test]
fn daemon_accepts_the_largest_valid_plan_batch() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(
        test_config(directory.path()),
        scenario_collector(["surge", "surge", "surge", "surge"]),
        "secret-tok",
        None,
    );
    let headers = vec![("Authorization", "Bearer secret-tok"), ("Content-Type", "application/json")];
    let body = maximal_valid_plan_body();
    assert!(body.len() > annona::daemon::MAX_POST_BODY_BYTES, "{}", body.len());
    let planned = request(server.address, "POST", "/api/plan", &headers, Some(&body));
    assert_eq!(planned.status, 200, "{}", planned.body);
    assert_eq!(planned.json()["plan"].as_array().unwrap().len(), 50);
}

#[test]
fn daemon_rejects_an_oversized_plan_body_with_a_clear_400() {
    let directory = tempfile::tempdir().unwrap();
    let server = start_server(
        test_config(directory.path()),
        scenario_collector(["surge", "surge", "surge", "surge"]),
        "secret-tok",
        None,
    );
    let headers = vec![("Authorization", "Bearer secret-tok"), ("Content-Type", "application/json")];
    let body = json!({"tasks": [{"key": "a"}], "available_models": vec!["x".repeat(100); 5000]}).to_string();
    let rejected = request(server.address, "POST", "/api/plan", &headers, Some(&body));
    assert_eq!(rejected.status, 400, "{}", rejected.body);
    assert!(rejected.body.contains("too large"), "{}", rejected.body);
}

#[test]
fn daemon_validates_the_plan_before_polling_the_overview() {
    let directory = tempfile::tempdir().unwrap();
    let failing: Arc<annona::collectors::CollectorFn> =
        Arc::new(|_config, _store, _probe| Err(annona::error::Error::runtime("no overview available")));
    let server = start_server(test_config(directory.path()), failing, "secret-tok", None);
    let headers = vec![("Authorization", "Bearer secret-tok"), ("Content-Type", "application/json")];
    let malformed = json!({"tasks": []}).to_string();
    assert_eq!(request(server.address, "POST", "/api/plan", &headers, Some(&malformed)).status, 400);
    let bad_family = json!({"tasks": [{"key": "a", "author_family": "claud"}]}).to_string();
    assert_eq!(request(server.address, "POST", "/api/plan", &headers, Some(&bad_family)).status, 400);
    let valid = json!({"tasks": [{"key": "a"}]}).to_string();
    assert_eq!(request(server.address, "POST", "/api/plan", &headers, Some(&valid)).status, 503);
}

#[test]
fn mcp_validates_the_plan_before_collecting_an_overview() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let failing: Arc<annona::collectors::CollectorFn> =
        Arc::new(|_config, _store, _probe| Err(annona::error::Error::runtime("no overview available")));
    let context = McpContext::new(config).with_store(store).with_collector(failing);
    let response = call_tool(&context, "annona_plan", json!({"tasks": [{"key": "a", "role": "wizard"}]}));
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("unsupported role"), "{text}");
}

#[test]
fn plan_never_reserves_a_model_outside_the_roles_allowed_set() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({
        "tasks": [
            {"key": "review", "role": "thermos", "author_family": "claude"},
            {"key": "fix", "role": "bug-fix", "importance": "critical"},
            {"key": "fan-out", "role": "swarm", "importance": "high"},
            {"key": "routine", "role": "swarm", "importance": "normal"},
        ],
        "available_models": ["gemini-4-hydrogen", "grok-4.7"],
    }))
    .unwrap();
    let result = plan(&store, &all_surge(), &request, NOW);
    let entries = result["plan"].as_array().unwrap();
    assert_eq!(decisions(&result), ["start_now", "queue", "queue", "start_now"]);
    let reviewer = store.find_reservation(&route_id(&entries[0])).unwrap().expect("reviewer reservation");
    assert_eq!(reviewer.model, "grok-4.7");
    assert_eq!(entries[0]["assignment"]["fallback"], Value::Null);
    for denied in [&entries[1], &entries[2]] {
        assert_eq!(denied["reason"], "assignment_unavailable");
        assert_eq!(denied["assignment"]["reason"], "primary_model_unavailable");
        assert!(store.find_reservation(&route_id(denied)).unwrap().is_none());
    }
    let routine = store.find_reservation(&route_id(&entries[3])).unwrap().expect("routine reservation");
    assert_eq!(routine.model, "gemini-4-hydrogen");
}

#[test]
fn plan_reserves_gemini_helium_with_xhigh_and_enforces_three_slot_ceiling() {
    let (_directory, store) = open_store();
    let request = PlanRequest::from_value(&json!({
        "tasks": [
            {"key": "f1", "role": "feature", "importance": "high"},
            {"key": "f2", "role": "refactoring", "importance": "high"},
            {"key": "f3", "role": "no-comments", "importance": "high"},
            {"key": "f4", "role": "feature", "importance": "high"},
        ],
        "available_models": ["gemini-helium"],
    }))
    .unwrap();
    let result = plan(&store, &all_surge(), &request, NOW);
    assert_eq!(decisions(&result), ["start_now", "start_now", "start_now", "queue"]);
    let entries = result["plan"].as_array().unwrap();
    for entry in &entries[..3] {
        assert_eq!(entry["assignment"]["target"]["pool_id"], "antigravity-gemini");
        assert_eq!(entry["assignment"]["target"]["model"], "gemini-helium");
        assert_eq!(entry["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));
        let reserved = store.find_reservation(&route_id(entry)).unwrap().expect("helium reservation");
        assert_eq!(reserved.pool_id, "antigravity-gemini");
        assert_eq!(reserved.model, "gemini-helium");
    }
    assert_eq!(entries[3]["reason"], "pool_limit");
    assert_eq!(result["active_counts"]["antigravity-gemini"], 3);
    assert_eq!(result["limits"]["antigravity-gemini"], 3);
}
