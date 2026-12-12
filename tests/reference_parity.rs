use annona::metrics::render_prometheus_metrics;
use annona::pacing::{apply_cross_provider_offload, evaluate_pool_pacing, recommend_routing, PacingInput};
use serde_json::Value;

fn fixture() -> Value {
    let text = include_str!("fixtures_reference.json");
    serde_json::from_str(text).expect("fixture parses")
}

fn decode(value: &Value) -> Option<f64> {
    match value {
        Value::Null => None,
        Value::String(text) if text == "nan" => Some(f64::NAN),
        Value::String(text) if text == "inf" => Some(f64::INFINITY),
        other => other.as_f64(),
    }
}

fn take_guidance(output: &mut Value) -> String {
    output["subagent_policy"]
        .as_object_mut()
        .and_then(|policy| policy.remove("guidance"))
        .and_then(|guidance| guidance.as_str().map(str::to_string))
        .expect("guidance string")
}

#[test]
fn pacing_matches_reference_outputs() {
    let fixture = fixture();
    let now = fixture["now"].as_f64().unwrap();
    let cases = fixture["pacing"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let input = &case["input"];
        let actual = evaluate_pool_pacing(&PacingInput {
            used_pct: decode(&input["used_pct"]),
            resets_at: decode(&input["resets_at"]),
            five_hour_used_pct: decode(&input["five_hour_used_pct"]),
            five_hour_resets_at: decode(&input["five_hour_resets_at"]),
            observed_pct_per_hour: decode(&input["observed_pct_per_hour"]),
            five_hour_burn_pct_per_hour: None,
            target_remaining_pct: decode(&input["target_remaining_pct"]).unwrap(),
            now_ts: Some(now),
            weekly_reset_elapsed: input["weekly_reset_elapsed"].as_bool().unwrap(),
        });
        let actual: serde_json::Map<String, Value> = actual
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "five_hour_burn_pct_per_hour" | "minutes_to_5h_cap"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let mut actual = Value::Object(actual);
        let mut expected = case["output"].clone();
        let actual_guidance = take_guidance(&mut actual);
        let expected_guidance = take_guidance(&mut expected);
        assert!(
            actual_guidance.starts_with(&expected_guidance),
            "guidance {actual_guidance:?} must extend {expected_guidance:?} for input: {input}"
        );
        assert_eq!(actual.to_string(), expected.to_string(), "input: {input}");
    }
}

#[test]
fn cross_provider_offload_matches_reference_outputs() {
    let fixture = fixture();
    let cases = fixture["routing"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let mut pools = case["pools"].as_array().unwrap().clone();
        apply_cross_provider_offload(&mut pools);
        let expected_pools = case["pools_after_offload"].as_array().unwrap();
        assert_eq!(
            Value::Array(pools.clone()).to_string(),
            Value::Array(expected_pools.clone()).to_string(),
            "offload for {}",
            case["pools"]
        );
    }
}

#[test]
fn routine_routing_selection_matches_reference_outputs() {
    let fixture = fixture();
    let cases = fixture["routing"].as_array().unwrap();
    let mut compared = 0;
    for case in cases {
        let kind = case["task_kind"].as_str().unwrap();
        let urgency = case["urgency"].as_str().unwrap();
        if urgency == "high" || kind == "architecture" {
            continue;
        }
        let pools = case["pools_after_offload"].as_array().unwrap();
        let actual = recommend_routing(pools, kind, urgency);
        let expected = &case["output"];
        let ids = |route: &Value| -> Vec<String> {
            route["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|candidate| candidate["pool_id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(ids(&actual), ids(expected), "candidates for {}", case["pools"]);
        for key in ["operating_mode", "offloaded_from", "offload_reason", "task_kind", "urgency"] {
            assert_eq!(actual[key], expected[key], "{key} for {}", case["pools"]);
        }
        assert_eq!(actual["recommended"]["pool_id"], expected["recommended"]["pool_id"]);
        compared += 1;
    }
    assert!(compared > 0);
}

#[test]
fn prometheus_text_matches_reference_output() {
    let fixture = fixture();
    let cases = fixture["metrics"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let actual = render_prometheus_metrics(&case["overview"]);
        assert_eq!(actual, case["text"].as_str().unwrap(), "overview: {}", case["overview"]);
    }
}
