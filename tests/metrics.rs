use annona::metrics::render_prometheus_metrics;
use serde_json::json;

#[test]
fn empty_overview_renders_nothing() {
    assert_eq!(render_prometheus_metrics(&json!({})), "");
    assert_eq!(render_prometheus_metrics(&json!(null)), "");
}

#[test]
fn pool_metrics_use_float_samples_and_integer_priorities() {
    let overview = json!({
        "pools": [{
            "pool_id": "claude",
            "provider": "claude",
            "pacing": {
                "used_pct": 40.0, "remaining_pct": 60.0, "gap_pct": null,
                "recommended_concurrency": 20, "min_subagents": 20, "max_subagents": null,
                "mode": "SURGE", "operating_mode": "BURN",
            },
            "spend": {"cost_7d_usd": 120.5},
        }, {
            "pool_id": "we\"ird\\id\n",
            "provider": null,
            "pacing": {},
        }],
        "colab": {"balance_cu": 1500.0},
    });
    let text = render_prometheus_metrics(&overview);
    assert!(text.contains("# HELP annona_pool_used_pct Weekly subscription quota used percentage.\n# TYPE annona_pool_used_pct gauge\n"));
    assert!(text.contains("annona_pool_used_pct{pool=\"claude\",provider=\"claude\"} 40.0\n"));
    assert!(text.contains("annona_pool_recommended_concurrency{pool=\"claude\",provider=\"claude\"} 20.0\n"));
    assert!(text.contains("annona_pool_min_subagents{pool=\"claude\",provider=\"claude\"} 20.0\n"));
    assert!(!text.contains("annona_pool_max_subagents{pool=\"claude\""));
    assert!(!text.contains("annona_pool_gap_pct"));
    assert!(text.contains("annona_pool_mode_priority{pool=\"claude\",provider=\"claude\",mode=\"SURGE\"} 4\n"));
    assert!(text.contains("annona_pool_operating_mode{pool=\"claude\",provider=\"claude\",operating_mode=\"BURN\"} 2\n"));
    assert!(text.contains("annona_pool_mode_priority{pool=\"we\\\"ird\\\\id\\n\",provider=\"unknown\",mode=\"OBSERVE_ONLY\"} -1\n"));
    assert!(text.contains("annona_pool_operating_mode{pool=\"we\\\"ird\\\\id\\n\",provider=\"unknown\",operating_mode=\"ECONOMY\"} 0\n"));
    assert!(text.contains("annona_pool_cost_7d_usd{pool=\"claude\",provider=\"claude\"} 120.5\n"));
    assert!(text.ends_with("annona_colab_balance_cu 1500.0\n"));
}

#[test]
fn colab_metric_is_skipped_without_finite_balance() {
    let overview = json!({"pools": [], "colab": {"balance_cu": null}});
    assert_eq!(render_prometheus_metrics(&overview), "");
}
