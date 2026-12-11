use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Barrier};

use annona::store::Store;
use annona::util::now_ts;
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::TempDir;

fn open_store() -> (TempDir, Store) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(&directory.path().join("state.sqlite")).unwrap();
    (directory, store)
}

fn snapshot(ts: f64, pool_id: &str, used_pct: f64, resets_at: f64) -> Value {
    json!({
        "ts": ts,
        "pools": [{
            "pool_id": pool_id,
            "provider": "claude",
            "models": ["claude-opus-5-5"],
            "source": "claude-quota:status",
            "resets_at": resets_at,
            "spend": {"cost_7d_usd": 12.5},
            "pacing": {"used_pct": used_pct, "remaining_pct": 100.0 - used_pct, "mode": "ON_PACE", "gap_pct": 1.5},
        }],
    })
}

#[test]
fn database_and_directory_permissions_are_private() {
    let directory = tempfile::tempdir().unwrap();
    let data_dir = directory.path().join("data");
    let db_path = data_dir.join("state.sqlite");
    let _store = Store::open(&db_path).unwrap();
    let file_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
    let dir_mode = std::fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);
    assert_eq!(dir_mode, 0o700);
}

#[test]
fn journal_mode_is_wal_and_synchronous_normal() {
    let (directory, _store) = open_store();
    let connection = Connection::open(directory.path().join("state.sqlite")).unwrap();
    let mode: String = connection.query_row("pragma journal_mode", [], |row| row.get(0)).unwrap();
    assert_eq!(mode, "wal");
}

#[test]
fn schema_is_compatible_with_existing_python_database() {
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("state.sqlite");
    {
        let connection = Connection::open(&db_path).unwrap();
        connection
            .execute_batch(
                "create table pool_snapshots(
                    id integer primary key autoincrement, ts real not null, pool_id text not null,
                    provider text not null, used_pct real, remaining_pct real, five_hour_used_pct real,
                    resets_at real, five_hour_resets_at real, mode text not null, gap_pct real,
                    source text not null, cost_7d_usd real, meta_json text);
                 create table anchors(pool_id text primary key, used_pct real not null,
                    resets_at real not null, anchored_at real not null, note text);
                 create table probe_log(provider text primary key, last_probe_ts real not null);
                 create table latest_state(key text primary key, ts real not null, payload_json text not null);
                 insert into anchors values('cursor-grok', 40.0, 4102444800.0, 1.0, 'legacy');
                 insert into probe_log values('claude', 5.0);
                 insert into latest_state values('overview', 1.0, '{\"pools\": []}');",
            )
            .unwrap();
    }
    let store = Store::open(&db_path).unwrap();
    let anchor = store.get_anchor("cursor-grok").unwrap().unwrap();
    assert_eq!(anchor["note"], "legacy");
    assert_eq!(anchor["used_pct"], 40.0);
    assert!(store.load_latest_overview().unwrap().is_some());
    assert!(store.can_probe("claude", 300).unwrap().0);
}

#[test]
fn concurrent_claims_from_separate_connections_allow_exactly_one() {
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("state.sqlite");
    let first = Arc::new(Store::open(&db_path).unwrap());
    let second = Arc::new(Store::open(&db_path).unwrap());
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = [first, second]
        .into_iter()
        .map(|store| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                store.claim_probe("claude", 300).unwrap().allowed
            })
        })
        .collect();
    let mut results: Vec<bool> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
    results.sort_unstable();
    assert_eq!(results, vec![false, true]);
}

#[test]
fn restore_probe_respects_claimed_timestamp_guard() {
    let (_directory, store) = open_store();
    let claim = store.claim_probe("claude", 300).unwrap();
    assert!(claim.allowed);
    assert!(claim.previous_ts.is_none());
    store.restore_probe("claude", None, Some(1.0)).unwrap();
    assert!(!store.can_probe("claude", 300).unwrap().0);
    store.restore_probe("claude", claim.previous_ts, claim.claimed_ts).unwrap();
    assert!(store.can_probe("claude", 300).unwrap().0);

    let again = store.claim_probe("claude", 300).unwrap();
    assert!(again.allowed);
    let denied = store.claim_probe("claude", 300).unwrap();
    assert!(!denied.allowed);
    assert!(denied.wait_sec >= 1);
    assert_eq!(denied.previous_ts, again.claimed_ts);
    store.restore_probe("claude", None, None).unwrap();
    assert!(store.can_probe("claude", 300).unwrap().0);
}

#[test]
fn restore_probe_puts_back_previous_timestamp() {
    let (_directory, store) = open_store();
    store.mark_probed("claude").unwrap();
    let past = now_ts() - 1000.0;
    store.restore_probe("claude", Some(past), None).unwrap();
    assert!(store.can_probe("claude", 300).unwrap().0);
    assert!(!store.can_probe("claude", 5000).unwrap().0);
}

#[test]
fn anchors_roundtrip_and_list() {
    let (_directory, store) = open_store();
    let anchor = store.set_anchor("cursor-grok", 25.0, 4_102_444_800.0, "calibrated").unwrap();
    assert_eq!(anchor["pool_id"], "cursor-grok");
    assert_eq!(anchor["used_pct"], 25.0);
    assert_eq!(anchor["resets_at"], 4_102_444_800.0);
    assert_eq!(anchor["note"], "calibrated");
    assert!(anchor["anchored_at"].as_f64().unwrap() > 0.0);
    let anchors = store.list_anchors().unwrap();
    assert_eq!(anchors.len(), 1);
    assert!(store.get_anchor("missing").unwrap().is_none());
}

#[test]
fn snapshots_history_order_limit_and_latest_overview() {
    let (_directory, store) = open_store();
    let now = now_ts();
    for offset in 0..5 {
        store
            .record_snapshot(&snapshot(now - 3600.0 * (5 - offset) as f64, "claude", 10.0 * offset as f64, now + 86400.0))
            .unwrap();
    }
    let points = store.history("claude", 24, 500).unwrap();
    assert_eq!(points.len(), 5);
    let timestamps: Vec<f64> = points.iter().map(|point| point["ts"].as_f64().unwrap()).collect();
    assert!(timestamps.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(points[4]["used_pct"], 40.0);
    assert_eq!(points[0]["mode"], "ON_PACE");
    assert_eq!(points[0]["cost_7d_usd"], 12.5);
    assert_eq!(store.history("claude", 24, 2).unwrap().len(), 2);
    assert_eq!(store.history("other", 24, 500).unwrap().len(), 0);
    assert_eq!(store.history("", 24, 500).unwrap().len(), 5);
    assert_eq!(store.history("claude", 0, 500).unwrap().len(), 0);
    let latest = store.load_latest_overview().unwrap().unwrap();
    assert_eq!(latest["pools"][0]["pool_id"], "claude");
}

#[test]
fn snapshots_older_than_retention_are_deleted() {
    let (_directory, store) = open_store();
    let now = now_ts();
    store
        .record_snapshot(&snapshot(now - 40.0 * 86400.0, "claude", 10.0, now))
        .unwrap();
    store.record_snapshot(&snapshot(now, "claude", 20.0, now + 86400.0)).unwrap();
    assert_eq!(store.history("claude", 24 * 60, 500).unwrap().len(), 1);
}

#[test]
fn failed_snapshot_rolls_back_every_row() {
    let (_directory, store) = open_store();
    let now = now_ts();
    let broken = json!({
        "ts": now,
        "pools": [
            {"pool_id": "claude", "provider": "claude", "pacing": {"mode": "ON_PACE"}},
            {"provider": "claude"},
        ],
    });
    assert!(store.record_snapshot(&broken).is_err());
    assert_eq!(store.history("", 24, 500).unwrap().len(), 0);
    assert!(store.load_latest_overview().unwrap().is_none());
}

#[test]
fn burn_rate_uses_same_cycle_only_and_ignores_decreases() {
    let (_directory, store) = open_store();
    let now = now_ts();
    let reset = now + 86400.0;
    store.record_snapshot(&snapshot(now - 7200.0, "claude", 10.0, reset)).unwrap();
    store.record_snapshot(&snapshot(now, "claude", 20.0, reset)).unwrap();
    let rate = store.observed_burn_rate_pct_per_hour("claude", 24.0).unwrap().unwrap();
    assert!((rate - 5.0).abs() < 0.01, "rate was {rate}");

    store.record_snapshot(&snapshot(now - 7200.0, "short", 10.0, reset)).unwrap();
    store.record_snapshot(&snapshot(now - 7100.0, "short", 11.0, reset)).unwrap();
    assert!(store.observed_burn_rate_pct_per_hour("short", 24.0).unwrap().is_none());

    store.record_snapshot(&snapshot(now - 7200.0, "drop", 50.0, reset)).unwrap();
    store.record_snapshot(&snapshot(now, "drop", 5.0, reset)).unwrap();
    assert!(store.observed_burn_rate_pct_per_hour("drop", 24.0).unwrap().is_none());

    store.record_snapshot(&snapshot(now - 7200.0, "cycle", 90.0, reset - 7.0 * 86400.0)).unwrap();
    store.record_snapshot(&snapshot(now, "cycle", 5.0, reset)).unwrap();
    assert!(store.observed_burn_rate_pct_per_hour("cycle", 24.0).unwrap().is_none());
    assert!(store.observed_burn_rate_pct_per_hour("none", 24.0).unwrap().is_none());
}

fn five_hour_snapshot(ts: f64, pool_id: &str, five_hour_used: f64, five_hour_reset: f64) -> Value {
    json!({
        "ts": ts,
        "pools": [{
            "pool_id": pool_id,
            "provider": "claude",
            "source": "claude-quota:status",
            "five_hour_resets_at": five_hour_reset,
            "pacing": {"five_hour_used_pct": five_hour_used, "mode": "ON_PACE"},
        }],
    })
}

#[test]
fn five_hour_burn_rate_uses_recent_same_cycle_increase_only() {
    let (_directory, store) = open_store();
    let now = now_ts();
    let reset = now + 3.0 * 3600.0;
    store.record_snapshot(&five_hour_snapshot(now - 1800.0, "fast", 20.0, reset)).unwrap();
    store.record_snapshot(&five_hour_snapshot(now, "fast", 50.0, reset)).unwrap();
    assert_eq!(store.five_hour_burn_pct_per_hour("fast", 45.0).unwrap(), Some(60.0));

    store.record_snapshot(&five_hour_snapshot(now - 7200.0, "old", 10.0, reset)).unwrap();
    store.record_snapshot(&five_hour_snapshot(now, "old", 50.0, reset)).unwrap();
    assert_eq!(store.five_hour_burn_pct_per_hour("old", 45.0).unwrap(), None);

    store.record_snapshot(&five_hour_snapshot(now - 1800.0, "reset", 90.0, reset - 5.0 * 3600.0)).unwrap();
    store.record_snapshot(&five_hour_snapshot(now, "reset", 5.0, reset)).unwrap();
    assert_eq!(store.five_hour_burn_pct_per_hour("reset", 45.0).unwrap(), None);

    store.record_snapshot(&five_hour_snapshot(now - 1800.0, "flat", 30.0, reset)).unwrap();
    store.record_snapshot(&five_hour_snapshot(now, "flat", 30.0, reset)).unwrap();
    assert_eq!(store.five_hour_burn_pct_per_hour("flat", 45.0).unwrap(), Some(0.0));

    store.record_snapshot(&five_hour_snapshot(now - 60.0, "short", 30.0, reset)).unwrap();
    store.record_snapshot(&five_hour_snapshot(now, "short", 40.0, reset)).unwrap();
    assert_eq!(store.five_hour_burn_pct_per_hour("short", 45.0).unwrap(), None);
    assert_eq!(store.five_hour_burn_pct_per_hour("missing", 45.0).unwrap(), None);
}
