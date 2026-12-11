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
        let actual = Value::Object(actual);
        assert_eq!(actual.to_string(), case["output"].to_string(), "input: {input}");
    }
}

#[test]
fn routing_and_offload_match_reference_outputs() {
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
        let actual = recommend_routing(
            &pools,
            case["task_kind"].as_str().unwrap(),
            case["urgency"].as_str().unwrap(),
        );
        assert_eq!(actual.to_string(), case["output"].to_string(), "route for {}", case["pools"]);
    }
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
