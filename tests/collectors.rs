mod support;

use annona::collectors::{
    collect_cursor_grok, collect_overview, collect_t3_usage_summary, parse_agy_usage_payload,
};
use annona::pacing::{evaluate_pool_pacing, PacingInput};
use annona::store::Store;
use annona::util::format_utc_timestamp;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde_json::{json, Value};
use support::test_config;

const NOW: f64 = 1_797_000_000.0;

fn agy_payload() -> Value {
    let future = format_utc_timestamp(NOW + 48.0 * 3600.0);
    let past = format_utc_timestamp(NOW - 3600.0);
    json!({"command": {"name": "usage", "data": {"groups": [
        {"name": "Gemini Models", "buckets": [
            {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.7, "reset_time": future},
            {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.95, "reset_time": future}]},
        {"name": "Claude and GPT models", "buckets": [
            {"id": "3p-weekly", "window": "weekly", "remaining_fraction": 0.0, "reset_time": past},
            {"id": "3p-5h", "window": "5h", "remaining_fraction": "not-a-number", "reset_time": "1970-01-01T00:00:00Z"}]},
        {"name": "Experimental Models", "buckets": [
            {"id": "exp-weekly", "window": "weekly", "remaining_fraction": 0.8, "reset_time": future}]},
    ]}}})
}

#[test]
fn agy_payload_splits_gemini_and_third_party_pools() {
    let parsed = parse_agy_usage_payload(&agy_payload(), Some(NOW));
    let ids: Vec<&str> = parsed.iter().map(|pool| pool["pool_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["antigravity-gemini", "antigravity-3p", "antigravity-experimental-models"]);
    assert_eq!(parsed[0]["used_pct"], 30.0);
    assert_eq!(parsed[0]["five_hour_used_pct"], 5.0);
    assert_eq!(parsed[1]["used_pct"], 0.0);
    assert!(parsed[1]["resets_at"].is_null());
    assert_eq!(parsed[1]["weekly_reset_elapsed"], true);
    assert!(parsed[1]["five_hour_used_pct"].is_null());
    assert_eq!(parsed[2]["used_pct"], 20.0);
    assert_eq!(parsed[0]["label"], "Antigravity · Gemini");
    assert_eq!(parsed[2]["label"], "Antigravity · Experimental Models");
    assert_eq!(parsed[0]["source"], "agy-usage-json");
    assert_eq!(parsed[0]["confidence"], "exact_cli");
    let gemini_models: Vec<&str> = parsed[0]["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(gemini_models.contains(&"gemini-helium"));
    assert!(gemini_models.contains(&"gemini-4-neon"));
}

#[test]
fn expired_agy_weekly_window_paces_as_economy() {
    let parsed = parse_agy_usage_payload(&agy_payload(), Some(NOW));
    let pool = &parsed[1];
    let paced = evaluate_pool_pacing(&PacingInput {
        used_pct: pool["used_pct"].as_f64(),
        resets_at: pool["resets_at"].as_f64(),
        five_hour_used_pct: pool["five_hour_used_pct"].as_f64(),
        five_hour_resets_at: pool["five_hour_resets_at"].as_f64(),
        now_ts: Some(NOW),
        weekly_reset_elapsed: pool["weekly_reset_elapsed"].as_bool().unwrap(),
        ..PacingInput::default()
    });
    assert_eq!(paced["mode"], "CONSERVE");
    assert_eq!(paced["operating_mode"], "ECONOMY");
    assert_eq!(paced["max_subagents"], 5);
    assert_eq!(paced["can_dispatch"], true);
}

#[test]
fn agy_duplicate_group_names_get_unique_ids_and_missing_weekly_is_flagged() {
    let payload = json!({"command": {"data": {"groups": [
        {"name": "Gemini A", "buckets": []},
        {"name": "Gemini B", "buckets": []},
        {"name": "", "buckets": []},
        {"name": "!!!", "buckets": [{"window": "weekly", "remaining_fraction": 2.0}]},
    ]}}});
    let parsed = parse_agy_usage_payload(&payload, Some(NOW));
    let ids: Vec<&str> = parsed.iter().map(|pool| pool["pool_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["antigravity-gemini", "antigravity-gemini-2", "antigravity-other", "antigravity-other-2"]);
    assert_eq!(parsed[0]["ok"], false);
    assert_eq!(parsed[0]["error"], "missing weekly bucket");
    assert_eq!(parsed[0]["confidence"], "unavailable");
    assert_eq!(parsed[2]["label"], "Antigravity · Other");
    assert_eq!(parsed[3]["used_pct"], 0.0);
    assert!(parse_agy_usage_payload(&json!({}), Some(NOW)).is_empty());
    assert!(parse_agy_usage_payload(&json!({"command": {"data": {"groups": "x"}}}), Some(NOW)).is_empty());
}

fn local_date(zone: &str, days_back: i64) -> String {
    let date = Timestamp::now()
        .to_zoned_datetime(TimeZone::get(zone).unwrap())
        .date();
    date.checked_sub(Span::new().days(days_back)).unwrap().to_string()
}

fn write_summary(directory: &std::path::Path, time_zone: Option<&str>, buckets: Value) {
    std::fs::create_dir_all(directory).unwrap();
    let mut summary = json!({"readAt": "2026-12-11T12:00:00Z", "buckets": buckets});
    if let Some(zone) = time_zone {
        summary["timeZone"] = json!(zone);
    }
    let payload = json!({"entries": [{"summary": summary}]});
    std::fs::write(directory.join("usage-summary-cache-v1.json"), payload.to_string()).unwrap();
}

#[test]
fn t3_summary_aggregates_by_provider_and_splits_antigravity_pools() {
    let directory = tempfile::tempdir().unwrap();
    let today = local_date("UTC", 0);
    let day_6 = local_date("UTC", 6);
    let day_7 = local_date("UTC", 7);
    write_summary(directory.path(), None, json!([
        {"day": today, "provider": "claude", "model": "claude-opus-5-5", "costUsd": 42.5, "cacheSavingsUsd": 15.0, "records": 100},
        {"day": day_6, "provider": "antigravity", "model": "gemini-4-neon", "costUsd": 10.0, "cacheSavingsUsd": 2.0, "records": 50},
        {"day": today, "provider": "antigravity", "model": "antigravity-model-1535", "costUsd": 5.0, "cacheSavingsUsd": 1.0, "records": 10},
        {"day": today, "provider": "antigravity", "model": "claude-sonnet-5-5", "costUsd": 25.0, "cacheSavingsUsd": 3.0, "records": 40},
        {"day": day_7, "provider": "claude", "model": "claude-opus-5-5", "costUsd": 999.0, "cacheSavingsUsd": 0.0, "records": 1},
        {"day": today, "provider": "claude", "model": "bad", "costUsd": "sk-ant-api03-badvalue", "cacheSavingsUsd": "nan", "records": "oops"},
        {"day": today, "provider": "Grok", "model": "grok-4.7", "costUsd": 3.0, "cacheSavingsUsd": 0.0, "records": 3},
        {"day": today, "provider": "", "model": "ghost", "costUsd": 77.0},
    ]));
    let summary = collect_t3_usage_summary(directory.path());
    assert_eq!(summary["ok"], true);
    assert_eq!(summary["read_at"], "2026-12-11T12:00:00Z");
    assert_eq!(summary["by_provider"]["claude"]["cost_7d_usd"], 42.5);
    assert_eq!(summary["by_provider"]["claude"]["records_7d"], 100);
    assert_eq!(summary["by_pool"]["antigravity-gemini"]["cost_7d_usd"], 15.0);
    assert_eq!(summary["by_pool"]["antigravity-gemini"]["cost_24h_usd"], 5.0);
    assert_eq!(summary["by_pool"]["antigravity-3p"]["cost_7d_usd"], 25.0);
    assert_eq!(summary["by_pool"]["antigravity-3p"]["cost_24h_usd"], 25.0);
    assert_eq!(summary["by_pool"]["cursor-grok"]["cost_7d_usd"], 3.0);
    assert_eq!(summary["by_provider"]["antigravity"]["cost_7d_usd"], 40.0);
    assert_eq!(summary["by_provider"]["antigravity"]["models_7d"]["claude-sonnet-5-5"], 25.0);
    assert!(summary["by_provider"].get("").is_none());
}

#[test]
fn t3_summary_failures_are_reported() {
    let directory = tempfile::tempdir().unwrap();
    let missing = collect_t3_usage_summary(directory.path());
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"], "usage-summary-cache-v1.json not found");
    let cache = directory.path().join("usage-summary-cache-v1.json");
    std::fs::write(&cache, "{not json").unwrap();
    assert_eq!(collect_t3_usage_summary(directory.path())["ok"], false);
    std::fs::write(&cache, r#"{"entries": []}"#).unwrap();
    assert_eq!(collect_t3_usage_summary(directory.path())["error"], "empty summary entries");
    std::fs::write(&cache, r#"{"entries": [{"summary": 5}]}"#).unwrap();
    assert_eq!(collect_t3_usage_summary(directory.path())["error"], "missing summary object");
}

#[test]
fn t3_summary_respects_summary_time_zone_for_today_bucket() {
    let west_day = local_date("Etc/GMT+12", 0);
    let east_buckets = json!([{"day": west_day, "provider": "claude", "model": "m", "costUsd": 4.0}]);

    let east = tempfile::tempdir().unwrap();
    write_summary(east.path(), Some("Pacific/Kiritimati"), east_buckets.clone());
    let east_summary = collect_t3_usage_summary(east.path());
    assert_eq!(east_summary["by_provider"]["claude"]["cost_7d_usd"], 4.0);
    assert_eq!(east_summary["by_provider"]["claude"]["cost_24h_usd"], 0.0);

    let west = tempfile::tempdir().unwrap();
    write_summary(west.path(), Some("Etc/GMT+12"), east_buckets);
    let west_summary = collect_t3_usage_summary(west.path());
    assert_eq!(west_summary["by_provider"]["claude"]["cost_24h_usd"], 4.0);

    let unknown = tempfile::tempdir().unwrap();
    write_summary(unknown.path(), Some("Not/AZone"), json!([{"day": local_date("UTC", 0), "provider": "claude", "model": "m", "costUsd": 1.0}]));
    assert_eq!(collect_t3_usage_summary(unknown.path())["by_provider"]["claude"]["cost_24h_usd"], 1.0);
}

#[test]
fn t3_summary_cache_invalidates_when_file_changes() {
    let directory = tempfile::tempdir().unwrap();
    let today = local_date("UTC", 0);
    write_summary(directory.path(), None, json!([{"day": today, "provider": "claude", "model": "m", "costUsd": 1.0}]));
    let first = collect_t3_usage_summary(directory.path());
    assert_eq!(first["by_provider"]["claude"]["cost_7d_usd"], 1.0);
    let second = collect_t3_usage_summary(directory.path());
    assert_eq!(first, second);
    write_summary(directory.path(), None, json!([{"day": today, "provider": "claude", "model": "m", "costUsd": 2.0, "records": 123456}]));
    let third = collect_t3_usage_summary(directory.path());
    assert_eq!(third["by_provider"]["claude"]["cost_7d_usd"], 2.0);
}

#[test]
fn cursor_pool_uses_future_anchor_and_ignores_expired_one() {
    let summary = json!({"by_pool": {"cursor-grok": {"cost_7d_usd": 15.0, "cost_24h_usd": 3.0, "records_7d": 9}}});
    let plain = collect_cursor_grok(&summary, None, Some(NOW));
    assert!(plain["used_pct"].is_null());
    assert_eq!(plain["source"], "t3-local-cache");
    assert_eq!(plain["confidence"], "tokens_only");
    assert_eq!(plain["spend"]["cost_7d_usd"], 15.0);
    assert_eq!(plain["spend"]["records_7d"], 9);

    let live = json!({"used_pct": 25.0, "resets_at": NOW + 3600.0});
    let anchored = collect_cursor_grok(&summary, Some(&live), Some(NOW));
    assert_eq!(anchored["used_pct"], 25.0);
    assert_eq!(anchored["source"], "anchored");
    assert_eq!(anchored["confidence"], "anchored_manual");

    let stale = json!({"used_pct": 25.0, "resets_at": NOW - 3600.0});
    assert!(collect_cursor_grok(&summary, Some(&stale), Some(NOW))["used_pct"].is_null());
}

#[test]
fn overview_with_missing_clis_is_economy_and_persisted() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Store::open(&config.db_path()).unwrap();
    let overview = collect_overview(&config, &store, false).unwrap();
    assert_eq!(overview["version"], annona::VERSION);
    assert_eq!(overview["summary"]["total_pools"], 4);
    assert_eq!(overview["summary"]["tracked_pct_pools"], 0);
    assert_eq!(overview["summary"]["global_operating_mode"], "ECONOMY");
    assert!(overview["colab"].is_null());
    let ids: Vec<&str> = overview["pools"].as_array().unwrap().iter().map(|pool| pool["pool_id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["claude", "antigravity-gemini", "cursor-grok", "opencode"]);
    assert_eq!(overview["pools"][0]["ok"], false);
    assert!(overview["pools"][0]["error"].as_str().unwrap().starts_with("binary not found"));
    assert_eq!(overview["pools"][0]["pacing"]["mode"], "OBSERVE_ONLY");
    assert_eq!(overview["pools"][0]["spend"]["cost_7d_usd"], 0.0);
    assert_eq!(store.load_latest_overview().unwrap().unwrap()["ts"], overview["ts"]);
}

#[test]
fn overview_applies_manual_anchor_and_marks_pool_tracked() {
    let directory = tempfile::tempdir().unwrap();
    let config = test_config(directory.path());
    let store = Store::open(&config.db_path()).unwrap();
    let resets_at = annona::util::now_ts() + 72.0 * 3600.0;
    store.set_anchor("cursor-grok", 25.0, resets_at, "manual").unwrap();
    let overview = collect_overview(&config, &store, false).unwrap();
    let cursor = overview["pools"].as_array().unwrap().iter().find(|pool| pool["pool_id"] == "cursor-grok").unwrap();
    assert_eq!(cursor["source"], "anchored");
    assert_eq!(cursor["pacing"]["used_pct"], 25.0);
    assert_eq!(overview["summary"]["tracked_pct_pools"], 1);
    assert_eq!(overview["summary"]["operating_modes"]["BURN"][0], "cursor-grok");
    assert_eq!(overview["summary"]["global_operating_mode"], "BURN");
}
