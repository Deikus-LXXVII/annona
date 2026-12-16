use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::error::{Error, Result};
use crate::util::{now_ts, round_to, truthy};

pub const RETENTION_SECONDS: f64 = 35.0 * 24.0 * 3600.0;

const SCHEMA: &str = "
create table if not exists pool_snapshots(
    id integer primary key autoincrement,
    ts real not null,
    pool_id text not null,
    provider text not null,
    used_pct real,
    remaining_pct real,
    five_hour_used_pct real,
    resets_at real,
    five_hour_resets_at real,
    mode text not null,
    gap_pct real,
    source text not null,
    cost_7d_usd real,
    meta_json text
);
create index if not exists idx_pool_snap_id_ts on pool_snapshots(pool_id, ts desc);
create index if not exists idx_pool_snap_ts on pool_snapshots(ts desc);

create table if not exists anchors(
    pool_id text primary key,
    used_pct real not null,
    resets_at real not null,
    anchored_at real not null,
    note text
);

create table if not exists probe_log(
    provider text primary key,
    last_probe_ts real not null
);

create table if not exists latest_state(
    key text primary key,
    ts real not null,
    payload_json text not null
);

create table if not exists route_decisions(
    route_id text primary key,
    ts real not null,
    role text not null,
    task_kind text not null,
    importance text not null,
    decision text not null,
    pool_id text,
    model text,
    author_family text,
    reason text not null
);
create index if not exists idx_route_decisions_ts on route_decisions(ts desc);

create table if not exists reservations(
    assignment_id text primary key,
    pool_id text not null,
    model text not null,
    role text not null,
    host text not null,
    resource_class text not null,
    owner_task_id text,
    state text not null,
    created_at real not null,
    expires_at real not null,
    heartbeat_at real not null
);
create index if not exists idx_reservations_state_pool on reservations(state, pool_id);
create index if not exists idx_reservations_state_host on reservations(state, host, resource_class);
";

const FIVE_HOUR_MIN_SPAN_SECONDS: f64 = 300.0;

const HISTORY_COLUMNS: [&str; 11] = [
    "ts",
    "pool_id",
    "provider",
    "used_pct",
    "remaining_pct",
    "five_hour_used_pct",
    "resets_at",
    "mode",
    "gap_pct",
    "source",
    "cost_7d_usd",
];

pub struct RouteDecisionRecord<'a> {
    pub route_id: &'a str,
    pub ts: f64,
    pub role: &'a str,
    pub task_kind: &'a str,
    pub importance: &'a str,
    pub decision: &'a str,
    pub pool_id: Option<&'a str>,
    pub model: Option<&'a str>,
    pub author_family: Option<&'a str>,
    pub reason: &'a str,
}

pub struct Store {
    db_path: PathBuf,
    connection: Mutex<Connection>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeClaim {
    pub allowed: bool,
    pub wait_sec: i64,
    pub previous_ts: Option<f64>,
    pub claimed_ts: Option<f64>,
}

fn restrict_permissions(path: &Path, mode: u32) {
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

fn optional_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

fn nonempty_str<'a>(value: Option<&'a Value>, default: &'a str) -> &'a str {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or(default)
}

fn required_str<'a>(pool: &'a Value, key: &'static str) -> Result<&'a str> {
    pool.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new("KeyError", key))
}

fn anchor_value(
    pool_id: String,
    used_pct: f64,
    resets_at: f64,
    anchored_at: f64,
    note: Option<String>,
) -> Value {
    json!({
        "pool_id": pool_id,
        "used_pct": used_pct,
        "resets_at": resets_at,
        "anchored_at": anchored_at,
        "note": note.unwrap_or_default(),
    })
}

fn cooldown_wait_sec(cooldown_sec: u64, elapsed: f64) -> i64 {
    ((cooldown_sec as f64 - elapsed).round_ties_even() as i64).max(1)
}

fn history_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut entry = Map::new();
    for (index, name) in HISTORY_COLUMNS.iter().enumerate() {
        let cell: rusqlite::types::Value = row.get(index)?;
        let value = match cell {
            rusqlite::types::Value::Integer(integer) => Value::from(integer),
            rusqlite::types::Value::Real(real) => Value::from(real),
            rusqlite::types::Value::Text(text) => Value::from(text),
            rusqlite::types::Value::Null | rusqlite::types::Value::Blob(_) => Value::Null,
        };
        entry.insert((*name).to_string(), value);
    }
    Ok(Value::Object(entry))
}

impl Store {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
            restrict_permissions(parent, 0o700);
        }
        let connection = Connection::open(db_path)?;
        connection.busy_timeout(Duration::from_secs(30))?;
        connection.query_row("pragma journal_mode=WAL", [], |row| row.get::<_, String>(0))?;
        connection.execute_batch("pragma synchronous=NORMAL")?;
        connection.execute_batch(SCHEMA)?;
        let store = Self {
            db_path: db_path.to_path_buf(),
            connection: Mutex::new(connection),
        };
        store.restrict_database_files();
        Ok(store)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    fn restrict_database_files(&self) {
        restrict_permissions(&self.db_path, 0o600);
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = self.db_path.clone().into_os_string();
            sidecar.push(suffix);
            let sidecar = PathBuf::from(sidecar);
            if sidecar.exists() {
                restrict_permissions(&sidecar, 0o600);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn immediate<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let connection = self.lock();
        connection.execute_batch("begin immediate")?;
        match work(&connection) {
            Ok(value) => {
                connection.execute_batch("commit")?;
                Ok(value)
            }
            Err(error) => {
                let _ = connection.execute_batch("rollback");
                Err(error)
            }
        }
    }

    fn insert_pool_snapshot(connection: &Connection, ts: f64, pool: &Value) -> Result<()> {
        let pacing = pool.get("pacing").unwrap_or(&Value::Null);
        let spend = pool.get("spend").unwrap_or(&Value::Null);
        let models = pool
            .get("models")
            .filter(|models| truthy(models))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let meta_json = serde_json::to_string(&json!({ "models": models }))?;
        connection.execute(
            "insert into pool_snapshots(
                 ts, pool_id, provider, used_pct, remaining_pct, five_hour_used_pct,
                 resets_at, five_hour_resets_at, mode, gap_pct, source, cost_7d_usd, meta_json
             ) values(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                ts,
                required_str(pool, "pool_id")?,
                required_str(pool, "provider")?,
                optional_f64(pacing.get("used_pct")),
                optional_f64(pacing.get("remaining_pct")),
                optional_f64(pacing.get("five_hour_used_pct")),
                optional_f64(pool.get("resets_at")),
                optional_f64(pool.get("five_hour_resets_at")),
                nonempty_str(pacing.get("mode"), "OBSERVE_ONLY"),
                optional_f64(pacing.get("gap_pct")),
                nonempty_str(pool.get("source"), "unknown"),
                optional_f64(spend.get("cost_7d_usd")),
                meta_json,
            ],
        )?;
        Ok(())
    }

    pub fn record_snapshot(&self, overview: &Value) -> Result<()> {
        let ts = overview
            .get("ts")
            .and_then(Value::as_f64)
            .filter(|value| *value != 0.0)
            .unwrap_or_else(now_ts);
        let cutoff = ts - RETENTION_SECONDS;
        let payload_json = serde_json::to_string(overview)?;
        let no_pools = Vec::new();
        let pools = overview
            .get("pools")
            .and_then(Value::as_array)
            .unwrap_or(&no_pools);
        self.immediate(|connection| {
            for pool in pools {
                Self::insert_pool_snapshot(connection, ts, pool)?;
            }
            connection.execute(
                "insert or replace into latest_state(key, ts, payload_json) values('overview', ?, ?)",
                params![ts, payload_json],
            )?;
            connection.execute("delete from pool_snapshots where ts < ?", params![cutoff])?;
            Ok(())
        })
    }

    pub(crate) fn insert_route_decision(connection: &Connection, record: &RouteDecisionRecord) -> Result<()> {
        let cutoff = record.ts - RETENTION_SECONDS;
        connection.execute(
            "insert into route_decisions(
                 route_id, ts, role, task_kind, importance, decision,
                 pool_id, model, author_family, reason
             ) values(?,?,?,?,?,?,?,?,?,?)",
            params![
                record.route_id,
                record.ts,
                record.role,
                record.task_kind,
                record.importance,
                record.decision,
                record.pool_id,
                record.model,
                record.author_family,
                record.reason,
            ],
        )?;
        connection.execute("delete from route_decisions where ts < ?", params![cutoff])?;
        Ok(())
    }

    pub fn record_route_decision(&self, record: &RouteDecisionRecord) -> Result<()> {
        self.immediate(|connection| Self::insert_route_decision(connection, record))
    }

    pub fn load_route_decision(&self, route_id: &str) -> Result<Option<Value>> {
        let connection = self.lock();
        let entry = connection
            .query_row(
                "select route_id, ts, role, task_kind, importance, decision, pool_id, model, author_family, reason
                 from route_decisions where route_id = ?",
                params![route_id],
                |row| {
                    Ok(json!({
                        "route_id": row.get::<_, String>(0)?,
                        "ts": row.get::<_, f64>(1)?,
                        "role": row.get::<_, String>(2)?,
                        "task_kind": row.get::<_, String>(3)?,
                        "importance": row.get::<_, String>(4)?,
                        "decision": row.get::<_, String>(5)?,
                        "pool_id": row.get::<_, Option<String>>(6)?,
                        "model": row.get::<_, Option<String>>(7)?,
                        "author_family": row.get::<_, Option<String>>(8)?,
                        "reason": row.get::<_, String>(9)?,
                    }))
                },
            )
            .optional()?;
        Ok(entry)
    }

    pub fn save_state(&self, key: &str, ts: f64, payload: &Value) -> Result<()> {
        let payload_json = serde_json::to_string(payload)?;
        self.immediate(|connection| {
            connection.execute(
                "insert or replace into latest_state(key, ts, payload_json) values(?, ?, ?)",
                params![key, ts, payload_json],
            )?;
            Ok(())
        })
    }

    pub fn load_state(&self, key: &str) -> Result<Option<(f64, Value)>> {
        let connection = self.lock();
        let entry: Option<(f64, String)> = connection
            .query_row(
                "select ts, payload_json from latest_state where key=?",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        Ok(entry.and_then(|(ts, text)| serde_json::from_str::<Value>(&text).ok().map(|payload| (ts, payload))))
    }

    pub fn load_latest_overview(&self) -> Result<Option<Value>> {
        let payload: Option<String> = {
            let connection = self.lock();
            connection
                .query_row(
                    "select payload_json from latest_state where key='overview'",
                    [],
                    |row| row.get(0),
                )
                .optional()?
        };
        Ok(payload
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(Value::is_object))
    }

    pub fn set_anchor(&self, pool_id: &str, used_pct: f64, resets_at: f64, note: &str) -> Result<Value> {
        let anchored_at = now_ts();
        self.immediate(|connection| {
            connection.execute(
                "insert or replace into anchors(pool_id, used_pct, resets_at, anchored_at, note)
                 values(?,?,?,?,?)",
                params![pool_id, used_pct, resets_at, anchored_at, note],
            )?;
            Ok(())
        })?;
        Ok(self.get_anchor(pool_id)?.unwrap_or(Value::Null))
    }

    pub fn get_anchor(&self, pool_id: &str) -> Result<Option<Value>> {
        let connection = self.lock();
        let anchor = connection
            .query_row(
                "select pool_id, used_pct, resets_at, anchored_at, note from anchors where pool_id=?",
                params![pool_id],
                |row| {
                    Ok(anchor_value(
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        Ok(anchor)
    }

    pub fn list_anchors(&self) -> Result<Map<String, Value>> {
        let connection = self.lock();
        let mut statement =
            connection.prepare("select pool_id, used_pct, resets_at, anchored_at, note from anchors")?;
        let rows = statement.query_map([], |row| {
            let pool_id: String = row.get(0)?;
            let anchor = anchor_value(pool_id.clone(), row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?);
            Ok((pool_id, anchor))
        })?;
        let mut anchors = Map::new();
        for row in rows {
            let (pool_id, anchor) = row?;
            anchors.insert(pool_id, anchor);
        }
        Ok(anchors)
    }

    fn last_probe_ts(connection: &Connection, provider: &str) -> Result<Option<f64>> {
        Ok(connection
            .query_row(
                "select last_probe_ts from probe_log where provider=?",
                params![provider],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn claim_probe(&self, provider: &str, cooldown_sec: u64) -> Result<ProbeClaim> {
        let now = now_ts();
        self.immediate(|connection| {
            let previous_ts = Self::last_probe_ts(connection, provider)?;
            if let Some(previous) = previous_ts {
                let elapsed = now - previous;
                if elapsed < cooldown_sec as f64 {
                    return Ok(ProbeClaim {
                        allowed: false,
                        wait_sec: cooldown_wait_sec(cooldown_sec, elapsed),
                        previous_ts,
                        claimed_ts: None,
                    });
                }
            }
            connection.execute(
                "insert or replace into probe_log(provider, last_probe_ts) values(?, ?)",
                params![provider, now],
            )?;
            Ok(ProbeClaim {
                allowed: true,
                wait_sec: 0,
                previous_ts,
                claimed_ts: Some(now),
            })
        })
    }

    pub fn restore_probe(&self, provider: &str, previous_ts: Option<f64>, claimed_ts: Option<f64>) -> Result<()> {
        self.immediate(|connection| {
            if let Some(claimed) = claimed_ts {
                if Self::last_probe_ts(connection, provider)? != Some(claimed) {
                    return Ok(());
                }
            }
            match previous_ts {
                None => {
                    connection.execute("delete from probe_log where provider=?", params![provider])?;
                }
                Some(previous) => {
                    connection.execute(
                        "insert or replace into probe_log(provider, last_probe_ts) values(?, ?)",
                        params![provider, previous],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn can_probe(&self, provider: &str, cooldown_sec: u64) -> Result<(bool, i64)> {
        let now = now_ts();
        let last = {
            let connection = self.lock();
            Self::last_probe_ts(&connection, provider)?
        };
        let Some(last_probe_ts) = last else {
            return Ok((true, 0));
        };
        let elapsed = now - last_probe_ts;
        if elapsed >= cooldown_sec as f64 {
            return Ok((true, 0));
        }
        Ok((false, cooldown_wait_sec(cooldown_sec, elapsed)))
    }

    pub fn mark_probed(&self, provider: &str) -> Result<()> {
        let now = now_ts();
        self.immediate(|connection| {
            connection.execute(
                "insert or replace into probe_log(provider, last_probe_ts) values(?, ?)",
                params![provider, now],
            )?;
            Ok(())
        })
    }

    pub fn observed_burn_rate_pct_per_hour(&self, pool_id: &str, lookback_hours: f64) -> Result<Option<f64>> {
        let cutoff = now_ts() - lookback_hours * 3600.0;
        let rows: Vec<(f64, f64, Option<f64>)> = {
            let connection = self.lock();
            let mut statement = connection.prepare(
                "select ts, used_pct, resets_at from pool_snapshots
                 where pool_id=? and ts >= ? and used_pct is not null
                 order by ts asc",
            )?;
            let mapped = statement.query_map(params![pool_id, cutoff], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let Some(&(latest_ts, latest_used, latest_reset)) = rows.last() else {
            return Ok(None);
        };
        let same_cycle: Vec<(f64, f64)> = rows
            .iter()
            .filter(|(_, _, reset)| match (latest_reset, reset) {
                (Some(latest), Some(current)) => (current - latest).abs() < 600.0,
                _ => true,
            })
            .map(|(ts, used, _)| (*ts, *used))
            .collect();
        if rows.len() < 2 || same_cycle.len() < 2 {
            return Ok(None);
        }
        let (first_ts, first_used) = same_cycle[0];
        let elapsed_hours = (latest_ts - first_ts) / 3600.0;
        if elapsed_hours < 0.25 {
            return Ok(None);
        }
        let delta = latest_used - first_used;
        if delta < 0.0 {
            return Ok(None);
        }
        Ok(Some(round_to(delta / elapsed_hours, 4)))
    }

    pub fn five_hour_burn_pct_per_hour(&self, pool_id: &str, window_minutes: f64) -> Result<Option<f64>> {
        let cutoff = now_ts() - window_minutes * 60.0;
        let rows: Vec<(f64, f64, Option<f64>)> = {
            let connection = self.lock();
            let mut statement = connection.prepare(
                "select ts, five_hour_used_pct, five_hour_resets_at from pool_snapshots
                 where pool_id=? and ts >= ? and five_hour_used_pct is not null
                 order by ts asc",
            )?;
            let mapped = statement.query_map(params![pool_id, cutoff], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        let Some(&(latest_ts, latest_used, latest_reset)) = rows.last() else {
            return Ok(None);
        };
        let same_cycle: Vec<(f64, f64)> = rows
            .iter()
            .filter(|(_, _, reset)| match (latest_reset, reset) {
                (Some(latest), Some(current)) => (current - latest).abs() < 600.0,
                _ => true,
            })
            .map(|(ts, used, _)| (*ts, *used))
            .collect();
        if same_cycle.len() < 2 {
            return Ok(None);
        }
        let (first_ts, first_used) = same_cycle[0];
        let elapsed_hours = (latest_ts - first_ts) / 3600.0;
        if elapsed_hours < FIVE_HOUR_MIN_SPAN_SECONDS / 3600.0 {
            return Ok(None);
        }
        let delta = latest_used - first_used;
        if delta < 0.0 {
            return Ok(None);
        }
        Ok(Some(round_to(delta / elapsed_hours, 4)))
    }

    pub fn history(&self, pool_id: &str, hours: i64, limit: i64) -> Result<Vec<Value>> {
        let cutoff = now_ts() - (hours.max(1) as f64) * 3600.0;
        let connection = self.lock();
        let select = "select ts, pool_id, provider, used_pct, remaining_pct, five_hour_used_pct,
                             resets_at, mode, gap_pct, source, cost_7d_usd from pool_snapshots";
        let mut points: Vec<Value> = if pool_id.is_empty() {
            let mut statement =
                connection.prepare(&format!("{select} where ts >= ? order by ts desc limit ?"))?;
            let mapped = statement.query_map(params![cutoff, limit], history_entry)?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let mut statement = connection
                .prepare(&format!("{select} where pool_id=? and ts >= ? order by ts desc limit ?"))?;
            let mapped = statement.query_map(params![pool_id, cutoff, limit], history_entry)?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        points.reverse();
        Ok(points)
    }
}
