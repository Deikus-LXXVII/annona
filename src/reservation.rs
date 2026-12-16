use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::store::{Store, RETENTION_SECONDS};

pub const RESERVATION_TTL_SECONDS: f64 = 1800.0;
pub const HEAVY_BUILDS_PER_HOST: i64 = 1;
pub const DEFAULT_HOST: &str = "local";

const STATIC_POOL_CEILINGS: [(&str, i64); 1] = [("antigravity-gemini", 3)];

pub fn normalize_host(text: &str) -> String {
    let normalized = text.trim().to_lowercase();
    if normalized.is_empty() {
        DEFAULT_HOST.to_string()
    } else {
        normalized
    }
}

pub const NOT_FOUND_KIND: &str = "NotFound";
pub const CONFLICT_KIND: &str = "Conflict";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceClass {
    Subagent,
    HeavyBuild,
}

impl ResourceClass {
    pub fn code(self) -> &'static str {
        match self {
            Self::Subagent => "subagent",
            Self::HeavyBuild => "heavy_build",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "subagent" => Some(Self::Subagent),
            "heavy_build" => Some(Self::HeavyBuild),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservationState {
    Planned,
    Active,
    Released,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservationEvent {
    Confirm,
    Heartbeat,
    Release,
    Expire,
}

impl ReservationState {
    pub fn code(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Active => "active",
            Self::Released => "released",
            Self::Expired => "expired",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "planned" => Some(Self::Planned),
            "active" => Some(Self::Active),
            "released" => Some(Self::Released),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }

    pub fn holds_slot(self) -> bool {
        matches!(self, Self::Planned | Self::Active)
    }

    pub fn apply(self, event: ReservationEvent) -> Option<Self> {
        match (self, event) {
            (Self::Planned | Self::Active, ReservationEvent::Confirm) => Some(Self::Active),
            (Self::Planned | Self::Active, ReservationEvent::Heartbeat) => Some(self),
            (Self::Planned | Self::Active | Self::Released, ReservationEvent::Release) => Some(Self::Released),
            (Self::Expired, ReservationEvent::Release) => Some(Self::Expired),
            (Self::Planned | Self::Active, ReservationEvent::Expire) => Some(Self::Expired),
            (Self::Released | Self::Expired, ReservationEvent::Expire) => Some(self),
            (Self::Released | Self::Expired, ReservationEvent::Confirm | ReservationEvent::Heartbeat) => None,
        }
    }
}

impl ReservationEvent {
    pub fn parse_action(action: &str) -> Option<Self> {
        match action {
            "confirm" => Some(Self::Confirm),
            "heartbeat" => Some(Self::Heartbeat),
            "release" => Some(Self::Release),
            _ => None,
        }
    }

    fn renews_lease(self) -> bool {
        matches!(self, Self::Confirm | Self::Heartbeat)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reservation {
    pub assignment_id: String,
    pub pool_id: String,
    pub model: String,
    pub role: String,
    pub host: String,
    pub resource_class: ResourceClass,
    pub owner_task_id: Option<String>,
    pub state: ReservationState,
    pub created_at: f64,
    pub expires_at: f64,
    pub heartbeat_at: f64,
}

impl Reservation {
    pub fn to_value(&self) -> Value {
        json!({
            "assignment_id": self.assignment_id,
            "pool_id": self.pool_id,
            "model": self.model,
            "role": self.role,
            "host": self.host,
            "resource_class": self.resource_class.code(),
            "owner_task_id": self.owner_task_id,
            "state": self.state.code(),
            "created_at": self.created_at,
            "expires_at": self.expires_at,
            "heartbeat_at": self.heartbeat_at,
        })
    }
}

pub struct NewReservation<'a> {
    pub assignment_id: &'a str,
    pub pool_id: &'a str,
    pub model: &'a str,
    pub role: &'a str,
    pub host: &'a str,
    pub resource_class: ResourceClass,
    pub owner_task_id: Option<&'a str>,
    pub created_at: f64,
}

pub fn static_pool_ceiling(pool_id: &str) -> Option<i64> {
    STATIC_POOL_CEILINGS
        .iter()
        .find(|(candidate, _)| *candidate == pool_id)
        .map(|(_, ceiling)| *ceiling)
}

pub fn pool_concurrency_limit(pool_id: &str, overview_pools: &[Value]) -> Option<i64> {
    let mode_cap = overview_pools
        .iter()
        .find(|pool| pool.get("pool_id").and_then(Value::as_str) == Some(pool_id))
        .and_then(|pool| pool.get("pacing"))
        .and_then(|pacing| pacing.get("max_subagents"))
        .and_then(Value::as_i64)
        .map(|cap| cap.max(0));
    match (static_pool_ceiling(pool_id), mode_cap) {
        (Some(ceiling), Some(cap)) => Some(ceiling.min(cap)),
        (ceiling, cap) => ceiling.or(cap),
    }
}

fn reservation_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Reservation> {
    let resource_class: String = row.get(5)?;
    let state: String = row.get(7)?;
    Ok(Reservation {
        assignment_id: row.get(0)?,
        pool_id: row.get(1)?,
        model: row.get(2)?,
        role: row.get(3)?,
        host: row.get(4)?,
        resource_class: ResourceClass::parse(&resource_class).unwrap_or(ResourceClass::Subagent),
        owner_task_id: row.get(6)?,
        state: ReservationState::parse(&state).unwrap_or(ReservationState::Expired),
        created_at: row.get(8)?,
        expires_at: row.get(9)?,
        heartbeat_at: row.get(10)?,
    })
}

const RESERVATION_COLUMNS: &str = "assignment_id, pool_id, model, role, host, resource_class, owner_task_id,
     state, created_at, expires_at, heartbeat_at";

pub fn load_reservation(connection: &Connection, assignment_id: &str) -> Result<Option<Reservation>> {
    Ok(connection
        .query_row(
            &format!("select {RESERVATION_COLUMNS} from reservations where assignment_id = ?"),
            params![assignment_id],
            reservation_from_row,
        )
        .optional()?)
}

pub fn expire_due(connection: &Connection, now: f64) -> Result<usize> {
    let expired = connection.execute(
        "update reservations set state = 'expired'
         where state in ('planned', 'active') and expires_at <= ?",
        params![now],
    )?;
    connection.execute(
        "delete from reservations where state in ('released', 'expired') and created_at < ?",
        params![now - RETENTION_SECONDS],
    )?;
    Ok(expired)
}

pub fn slot_counts_by_pool(connection: &Connection) -> Result<HashMap<String, i64>> {
    let mut statement = connection.prepare(
        "select pool_id, count(*) from reservations
         where state in ('planned', 'active') group by pool_id",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
    Ok(rows.collect::<std::result::Result<HashMap<_, _>, _>>()?)
}

pub fn heavy_build_counts_by_host(connection: &Connection) -> Result<HashMap<String, i64>> {
    let mut statement = connection.prepare(
        "select host, count(*) from reservations
         where state in ('planned', 'active') and resource_class = 'heavy_build' group by host",
    )?;
    let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
    let mut counts: HashMap<String, i64> = HashMap::new();
    for row in rows {
        let (host, count) = row?;
        *counts.entry(normalize_host(&host)).or_insert(0) += count;
    }
    Ok(counts)
}

pub fn insert_planned(connection: &Connection, reservation: &NewReservation) -> Result<f64> {
    let expires_at = reservation.created_at + RESERVATION_TTL_SECONDS;
    connection.execute(
        "insert into reservations(
             assignment_id, pool_id, model, role, host, resource_class, owner_task_id,
             state, created_at, expires_at, heartbeat_at
         ) values(?,?,?,?,?,?,?,'planned',?,?,?)",
        params![
            reservation.assignment_id,
            reservation.pool_id,
            reservation.model,
            reservation.role,
            normalize_host(reservation.host),
            reservation.resource_class.code(),
            reservation.owner_task_id,
            reservation.created_at,
            expires_at,
            reservation.created_at,
        ],
    )?;
    Ok(expires_at)
}

impl Store {
    pub fn expire_stale_reservations(&self, now: f64) -> Result<usize> {
        self.immediate(|connection| expire_due(connection, now))
    }

    pub fn find_reservation(&self, assignment_id: &str) -> Result<Option<Reservation>> {
        self.immediate(|connection| load_reservation(connection, assignment_id))
    }

    pub fn apply_reservation_event(
        &self,
        assignment_id: &str,
        event: ReservationEvent,
        now: f64,
    ) -> Result<Reservation> {
        self.immediate(|connection| {
            expire_due(connection, now)?;
            Ok(transition_reservation(connection, assignment_id, event, now))
        })?
    }
}

fn transition_reservation(
    connection: &Connection,
    assignment_id: &str,
    event: ReservationEvent,
    now: f64,
) -> Result<Reservation> {
    let Some(current) = load_reservation(connection, assignment_id)? else {
        return Err(Error::new(NOT_FOUND_KIND, format!("unknown assignment_id: {assignment_id}")));
    };
    let Some(next_state) = current.state.apply(event) else {
        return Err(Error::new(
            CONFLICT_KIND,
            format!(
                "reservation {assignment_id} is {}; call annona_plan again for a new slot",
                current.state.code()
            ),
        ));
    };
    let mut updated = current;
    updated.state = next_state;
    if event.renews_lease() {
        updated.expires_at = now + RESERVATION_TTL_SECONDS;
        updated.heartbeat_at = now;
    }
    connection.execute(
        "update reservations set state = ?, expires_at = ?, heartbeat_at = ? where assignment_id = ?",
        params![updated.state.code(), updated.expires_at, updated.heartbeat_at, assignment_id],
    )?;
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: [ReservationEvent; 4] = [
        ReservationEvent::Confirm,
        ReservationEvent::Heartbeat,
        ReservationEvent::Release,
        ReservationEvent::Expire,
    ];

    #[test]
    fn terminal_states_never_return_to_a_slot_holding_state() {
        for terminal in [ReservationState::Released, ReservationState::Expired] {
            for event in EVENTS {
                if let Some(next) = terminal.apply(event) {
                    assert!(!next.holds_slot(), "{terminal:?} + {event:?} -> {next:?}");
                }
            }
        }
    }

    #[test]
    fn every_event_is_idempotent_where_it_is_allowed() {
        let states = [
            ReservationState::Planned,
            ReservationState::Active,
            ReservationState::Released,
            ReservationState::Expired,
        ];
        for state in states {
            for event in EVENTS {
                if let Some(once) = state.apply(event) {
                    assert_eq!(once.apply(event), Some(once), "{state:?} + {event:?}");
                }
            }
        }
    }

    #[test]
    fn mode_cap_and_static_ceiling_combine_to_the_smaller_limit() {
        let pools = [
            json!({"pool_id": "antigravity-gemini", "pacing": {"max_subagents": 5}}),
            json!({"pool_id": "claude", "pacing": {"max_subagents": 5}}),
            json!({"pool_id": "cursor-grok", "pacing": {"max_subagents": null}}),
            json!({"pool_id": "antigravity-3p", "pacing": {"max_subagents": 0}}),
        ];
        assert_eq!(pool_concurrency_limit("antigravity-gemini", &pools), Some(3));
        assert_eq!(pool_concurrency_limit("claude", &pools), Some(5));
        assert_eq!(pool_concurrency_limit("cursor-grok", &pools), None);
        assert_eq!(pool_concurrency_limit("antigravity-3p", &pools), Some(0));
        assert_eq!(pool_concurrency_limit("antigravity-gemini", &[]), Some(3));
    }
}
