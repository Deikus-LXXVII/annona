mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;

use annona::mcp::{handle_request, tools, McpContext};
use annona::store::Store;
use serde_json::{json, Value};
use support::{fake_collector, scenario_collector, test_config};

fn context() -> (tempfile::TempDir, McpContext) {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let context = McpContext::new(config).with_store(store).with_collector(fake_collector());
    (directory, context)
}

fn call(context: &McpContext, name: &str, arguments: Value) -> Value {
    handle_request(
        &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": name, "arguments": arguments}}),
        context,
    )
    .unwrap()
}

fn payload(response: &Value) -> Value {
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn error_text(response: &Value) -> String {
    assert_eq!(response["result"]["isError"], true, "{response}");
    response["result"]["content"][0]["text"].as_str().unwrap().to_string()
}

#[test]
fn protocol_level_errors_use_json_rpc_codes() {
    let (_directory, context) = context();
    assert_eq!(handle_request(&json!([]), &context).unwrap()["error"]["code"], -32600);
    assert_eq!(handle_request(&json!("text"), &context).unwrap()["error"]["code"], -32600);
    let bad_initialize = json!({"jsonrpc": "2.0", "id": 9, "method": "initialize", "params": ["bad"]});
    assert_eq!(handle_request(&bad_initialize, &context).unwrap()["error"]["code"], -32602);
    let bad_call = json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": "bad"});
    assert_eq!(handle_request(&bad_call, &context).unwrap()["error"]["code"], -32602);
    let unknown = handle_request(&json!({"jsonrpc": "2.0", "id": 3, "method": "nope"}), &context).unwrap();
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(unknown["error"]["message"], "Method not found: nope");
    assert!(handle_request(&json!({"jsonrpc": "2.0", "method": "nope"}), &context).is_none());
    assert!(handle_request(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), &context).is_none());
}

#[test]
fn initialize_ping_and_list() {
    let (_directory, context) = context();
    let init = handle_request(
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
        &context,
    )
    .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "annona");
    assert_eq!(init["result"]["serverInfo"]["version"], annona::VERSION);
    assert_eq!(init["result"]["capabilities"], json!({"tools": {}}));
    let default_version = handle_request(&json!({"jsonrpc": "2.0", "id": 2, "method": "initialize"}), &context).unwrap();
    assert_eq!(default_version["result"]["protocolVersion"], "2024-11-05");
    let ping = handle_request(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}), &context).unwrap();
    assert_eq!(ping["result"], json!({}));

    let listed = handle_request(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}), &context).unwrap();
    let names: Vec<&str> = listed["result"]["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["annona_status", "annona_route", "annona_plan", "annona_reserve", "annona_history", "annona_anchor", "annona_probe"]);
    for tool in tools().as_array().unwrap() {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{}", tool["name"]);
    }
}

#[test]
fn argument_validation_is_strict() {
    let (_directory, context) = context();
    assert!(error_text(&call(&context, "annona_status", json!({"bogus": 1}))).contains("unknown parameter(s): bogus. Allowed: refresh, verbose"));
    assert!(error_text(&call(&context, "annona_status", json!({"refresh": "yes"}))).contains("refresh must be boolean"));
    assert!(error_text(&call(&context, "annona_route", json!({"task_kind": "sleep"}))).contains("task_kind must be one of ['architecture', 'code', 'general', 'research', 'review']"));
    assert!(error_text(&call(&context, "annona_route", json!({"urgency": "later"}))).contains("urgency must be one of ['normal', 'high']"));
    assert!(error_text(&call(&context, "annona_history", json!({"hours": 0}))).contains("hours must be >= 1"));
    assert!(error_text(&call(&context, "annona_history", json!({"hours": 841}))).contains("hours must be <= 840"));
    assert!(error_text(&call(&context, "annona_history", json!({"hours": 1.5}))).contains("hours must be integer"));
    assert!(error_text(&call(&context, "annona_history", json!({"hours": true}))).contains("hours must be integer"));
    assert!(error_text(&call(&context, "annona_anchor", json!({"pool_id": "x"}))).contains("missing required parameter: used_pct"));
    assert!(error_text(&call(&context, "annona_anchor", json!({"pool_id": "x", "used_pct": 101, "resets_at": "2099-01-01T00:00:00Z"}))).contains("used_pct must be <= 100"));
    assert!(error_text(&call(&context, "annona_anchor", json!({"pool_id": "  ", "used_pct": 1, "resets_at": "2099-01-01T00:00:00Z"}))).contains("pool_id must be non-empty"));
    assert!(error_text(&call(&context, "annona_anchor", json!({"pool_id": "x", "used_pct": true, "resets_at": "2099-01-01T00:00:00Z"}))).contains("used_pct must be finite number"));
    assert!(error_text(&call(&context, "annona_anchor", json!({"pool_id": "x", "used_pct": 1, "resets_at": "2001-01-01T00:00:00Z"}))).contains("resets_at must be a future ISO-8601 timestamp"));
    assert!(error_text(&call(&context, "annona_probe", json!({"provider": "grok"}))).contains("provider must be one of ['all', 'claude', 'antigravity', 'opencode']"));
    assert!(error_text(&call(&context, "annona_missing", json!({}))).contains("unknown tool: annona_missing"));
    assert!(error_text(&call(&context, "annona_status", json!([]))).contains("arguments must be a JSON object"));
    let nulls = call(&context, "annona_status", json!({"refresh": null, "verbose": null}));
    assert!(nulls["result"].get("isError").is_none());
}

#[test]
fn errors_are_scrubbed() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let failing = Arc::new(|_: &annona::config::Config, _: &Store, _: bool| -> annona::error::Result<Value> {
        Err(annona::error::Error::runtime("Bearer sk-ant-api03-verysecretvalue12345"))
    });
    let context = McpContext::new(config).with_collector(failing);
    let text = error_text(&call(&context, "annona_status", json!({})));
    assert!(text.starts_with("Error: RuntimeError: "));
    assert!(text.contains("[REDACTED]"));
    assert!(!text.contains("verysecretvalue12345"));
}

#[test]
fn status_is_compact_by_default_and_verbose_on_request() {
    let (_directory, context) = context();
    let response = call(&context, "annona_status", json!({}));
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("\n  "));
    assert!(!text.contains("guidance"));
    let compact: Value = serde_json::from_str(text).unwrap();
    assert_eq!(compact["pools"].as_array().unwrap().len(), 2);
    assert_eq!(compact["pools"][0]["pool_id"], "claude");
    assert_eq!(compact["pools"][0]["used_pct"], 40.0);
    assert_eq!(compact["pools"][0]["cost_7d_usd"], 120.5);
    assert!(compact["pools"][0].get("reason").is_none());
    assert_eq!(compact["colab"]["balance_cu"], 1500.0);

    let verbose = payload(&call(&context, "annona_status", json!({"verbose": true, "refresh": true})));
    assert!(verbose["pools"][0]["pacing"]["subagent_policy"]["guidance"].is_string());
    assert_eq!(verbose["version"], annona::VERSION);
}

#[test]
fn route_compacts_recommendation() {
    let (_directory, context) = context();
    let compact = payload(&call(&context, "annona_route", json!({"task_kind": "code"})));
    assert_eq!(compact["recommended"]["pool_id"], "claude");
    assert_eq!(compact["task_kind"], "code");
    assert_eq!(compact["recommended"]["consolidate_tasks"], false);
    assert!(compact.get("offloaded_from").is_none());
    let verbose = payload(&call(&context, "annona_route", json!({"task_kind": "review", "urgency": "high", "verbose": true})));
    assert_eq!(verbose["urgency"], "high");
    assert!(verbose["candidates"].is_array());
}

#[test]
fn probe_enforces_cooldown_between_calls() {
    let (_directory, context) = context();
    let first = payload(&call(&context, "annona_probe", json!({"provider": "claude"})));
    assert_eq!(first["status"], "ok");
    let second = payload(&call(&context, "annona_probe", json!({"provider": "claude"})));
    assert_eq!(second["status"], "cooldown");
    assert!(second["cooldown_remaining_sec"].as_i64().unwrap() >= 1);
    let other = payload(&call(&context, "annona_probe", json!({"provider": "opencode"})));
    assert_eq!(other["status"], "ok");
}

#[test]
fn failed_probe_releases_the_claimed_slot() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let failing = Arc::new(|_: &annona::config::Config, _: &Store, _: bool| -> annona::error::Result<Value> {
        Err(annona::error::Error::runtime("collector exploded"))
    });
    let context = McpContext::new(config).with_store(Arc::clone(&store)).with_collector(failing);
    assert!(error_text(&call(&context, "annona_probe", json!({"provider": "claude"}))).contains("collector exploded"));
    assert!(store.can_probe("claude", 300).unwrap().0);
}

#[test]
fn anchor_and_history_tools_use_the_store() {
    let (_directory, context) = context();
    let anchored = payload(&call(
        &context,
        "annona_anchor",
        json!({"pool_id": " cursor-grok ", "used_pct": 25, "resets_at": "2099-01-01T00:00:00Z", "note": "n".repeat(300)}),
    ));
    assert_eq!(anchored["anchor"]["pool_id"], "cursor-grok");
    assert_eq!(anchored["anchor"]["used_pct"], 25.0);
    assert_eq!(anchored["anchor"]["note"].as_str().unwrap().len(), 200);
    assert_eq!(anchored["overview"]["pools"].as_array().unwrap().len(), 2);

    let history = payload(&call(&context, "annona_history", json!({"pool_id": "claude", "hours": 24})));
    assert_eq!(history["pool_id"], "claude");
    assert_eq!(history["hours"], 24);
    assert_eq!(history["count"], 1);
    let everything = payload(&call(&context, "annona_history", json!({})));
    assert!(everything["pool_id"].is_null());
    assert_eq!(everything["hours"], 168);
}

#[test]
fn stdio_server_speaks_json_lines_through_the_symlink_name() {
    let directory = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_annona"))
        .arg0("annona-mcp")
        .env("ANNONA_DATA_DIR", directory.path())
        .env("ANNONA_T3_USERDATA", directory.path().join("t3"))
        .env("ANNONA_FORNAX_URL", "")
        .env("ANNONA_CLAUDE_QUOTA_BIN", "annona-test-missing")
        .env("ANNONA_AGY_BIN", "annona-test-missing")
        .env("ANNONA_OPENCODE_BIN", "annona-test-missing")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut exchange = |line: &str| -> Value {
        writeln!(stdin, "{line}").unwrap();
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        serde_json::from_str(&response).unwrap()
    };
    let listed = exchange(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 7);
    let status = exchange(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"annona_status","arguments":{"refresh":true}}}"#);
    let compact: Value = serde_json::from_str(status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(compact["summary"]["total_pools"], 4);
    let route = exchange(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"annona_route","arguments":{"task_kind":"code"}}}"#);
    let route_payload: Value = serde_json::from_str(route["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(route_payload["task_kind"], "code");
    let parse_error = exchange("{broken");
    assert_eq!(parse_error["error"]["code"], -32700);
    assert!(parse_error["id"].is_null());
    let invalid = exchange("[1,2]");
    assert_eq!(invalid["error"]["code"], -32600);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

fn scenario_context(states: [&'static str; 4]) -> (tempfile::TempDir, McpContext) {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Arc::new(Store::open(&config.db_path()).unwrap());
    let context = McpContext::new(config).with_store(store).with_collector(scenario_collector(states));
    (directory, context)
}

#[test]
fn route_schema_exposes_pstack_roles_and_importance() {
    let route = tools()
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "annona_route")
        .unwrap()
        .clone();
    let properties = &route["inputSchema"]["properties"];
    assert_eq!(properties["role"]["enum"], json!(annona::pacing::PSTACK_ROLES));
    assert_eq!(properties["importance"]["enum"], json!(["normal", "high", "critical"]));
    assert!(route["description"].as_str().unwrap().contains("pstack"));
    assert!(route["description"].as_str().unwrap().contains("High/critical"));
}

#[test]
fn route_rejects_invalid_role_and_importance() {
    let (_directory, context) = context();
    assert!(error_text(&call(&context, "annona_route", json!({"role": "wizard"}))).contains("role must be one of ['feature', 'refactoring', 'bug-fix'"));
    assert!(error_text(&call(&context, "annona_route", json!({"importance": "urgent"}))).contains("importance must be one of ['normal', 'high', 'critical']"));
    assert!(error_text(&call(&context, "annona_route", json!({"role": 3}))).contains("role must be string"));
}

#[test]
fn compact_route_keeps_critical_opus_on_claude_and_uses_helium_for_sonnet_roles() {
    let (_directory, context) = scenario_context(["conserve", "conserve", "surge", "observe"]);
    let compact = payload(&call(&context, "annona_route", json!({"task_kind": "code", "importance": "critical", "refresh": true})));
    assert_eq!(compact["role"], "feature");
    assert_eq!(compact["task_kind"], "code");
    assert_eq!(compact["pstack_model"], "sonnet");
    assert_eq!(compact["recommended_models"], json!(["claude-sonnet-5-6", "gemini-helium"]));
    assert_eq!(compact["importance"], "critical");
    assert_eq!(compact["quality_priority"], true);
    assert_eq!(compact["operating_mode"], "BURN");
    assert_eq!(compact["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(compact["recommended"]["model_fit"], "best_fit");
    assert_eq!(compact["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(compact["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));
    assert_eq!(compact["offloaded_from"], "claude");
    assert!(compact.get("offload_suppressed").is_none());
    assert!(compact.get("quality_hold").is_none());

    let opus_bug_fix = payload(&call(&context, "annona_route", json!({"role": "bug-fix", "importance": "critical", "refresh": true})));
    assert_eq!(opus_bug_fix["role"], "bug-fix");
    assert_eq!(opus_bug_fix["pstack_model"], "opus");
    assert_eq!(opus_bug_fix["operating_mode"], "ECONOMY");
    assert_eq!(opus_bug_fix["recommended"]["pool_id"], "claude");
    assert_eq!(opus_bug_fix["recommended"]["model_fit"], "best_fit");
    assert!(opus_bug_fix.get("offloaded_from").is_none());
    let bug_fix_alternatives = opus_bug_fix.get("alternatives").and_then(Value::as_array).cloned().unwrap_or_default();
    assert!(bug_fix_alternatives.iter().all(|alternative| alternative["pool_id"] != "antigravity-gemini"));

    let reviewer = payload(&call(&context, "annona_route", json!({"role": "thermos", "importance": "critical", "refresh": true})));
    assert_eq!(reviewer["recommended"]["pool_id"], "claude");
    assert_eq!(reviewer["recommended"]["model_fit"], "best_fit");
    assert_eq!(reviewer["offload_suppressed"], true);
    assert!(reviewer["offload_suppressed_reason"].as_str().unwrap().contains("antigravity-gemini"));
    assert!(reviewer["routing_guidance"].as_str().unwrap().contains("limits are tight"));
    assert!(reviewer.get("quality_hold").is_none());
    assert!(reviewer.get("offloaded_from").is_none());
    let gemini = reviewer["alternatives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|alternative| alternative["pool_id"] == "antigravity-gemini")
        .unwrap();
    assert_eq!(gemini["model_fit"], "fallback");
}

#[test]
fn compact_route_reports_quality_hold_and_role_fields() {
    let (_directory, context) = scenario_context(["cooldown", "cooldown", "surge", "observe"]);
    let held = payload(&call(&context, "annona_route", json!({"role": "bug-fix", "refresh": true})));
    assert_eq!(held["role"], "bug-fix");
    assert_eq!(held["pstack_model"], "opus");
    assert_eq!(held["importance"], "high");
    assert_eq!(held["quality_hold"], true);
    assert_eq!(held["offload_suppressed"], true);
    assert_eq!(held["recommended"]["can_dispatch"], false);
    assert!(held["routing_guidance"].as_str().unwrap().contains("Quality hold"));
    let routine = payload(&call(&context, "annona_route", json!({"task_kind": "code"})));
    assert_eq!(routine["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(routine["recommended"]["model_fit"], "best_fit");
    assert_eq!(routine["assignment"]["target"]["model"], "gemini-helium");
    assert_eq!(routine["assignment"]["target"]["options"], json!({"thought_level": "xhigh"}));
    assert_eq!(routine["offloaded_from"], "claude");
    assert!(routine["offload_reason"].as_str().unwrap().contains("antigravity-gemini"));
    assert!(routine.get("offload_suppressed").is_none());
    assert!(routine.get("quality_hold").is_none());
    assert!(routine.get("routing_guidance").is_none());
    let routine_opus = payload(&call(&context, "annona_route", json!({"role": "bug-fix", "importance": "normal"})));
    assert_eq!(routine_opus["recommended"]["pool_id"], "antigravity-gemini");
    assert_eq!(routine_opus["recommended"]["model_fit"], "fallback");
    assert_eq!(routine_opus["offloaded_from"], "claude");
    let verbose = payload(&call(&context, "annona_route", json!({"role": "swarm", "verbose": true})));
    assert_eq!(verbose["pstack_skill"], "swarm");
    assert!(verbose["routing_guidance"].is_string());
    assert!(verbose["candidates"][0]["model_fit"].is_string());
}
