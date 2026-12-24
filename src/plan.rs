use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::assignment::{declared_author_family, evaluate_route, AssignmentFilters};
use crate::error::{Error, Result};
use crate::pacing::{RouteRequest, IMPORTANCE_LEVELS, PSTACK_ROLES, TASK_KINDS};
use crate::pools::POOL_REGISTRY;
use crate::reservation::{
    expire_due, heavy_build_counts_by_host, insert_planned, pool_concurrency_limit, slot_counts_by_pool,
    normalize_host, NewReservation, ReservationEvent, ResourceClass, HEAVY_BUILDS_PER_HOST,
};
use crate::store::Store;

pub const MAX_PLAN_TASKS: usize = 50;
pub const MAX_AVAILABLE_MODELS: usize = 64;
const MAX_TEXT_CHARACTERS: usize = 100;
const TASK_FIELDS: [&str; 7] = [
    "key",
    "role",
    "importance",
    "task_kind",
    "author_family",
    "resource_class",
    "host",
];

const WORST_ENCODED_BYTES_PER_CHARACTER: usize = 6;
const WORST_ENCODED_TEXT_BYTES: usize = MAX_TEXT_CHARACTERS * WORST_ENCODED_BYTES_PER_CHARACTER + 2;
const JSON_OBJECT_ENVELOPE_BYTES: usize = 64;

const fn worst_encoded_task_bytes() -> usize {
    let mut total = 2;
    let mut index = 0;
    while index < TASK_FIELDS.len() {
        total += TASK_FIELDS[index].len() + 3 + 1 + WORST_ENCODED_TEXT_BYTES;
        index += 1;
    }
    total
}

pub const MAX_PLAN_BODY_BYTES: usize = JSON_OBJECT_ENVELOPE_BYTES
    + MAX_PLAN_TASKS * (worst_encoded_task_bytes() + 1)
    + MAX_AVAILABLE_MODELS * (WORST_ENCODED_TEXT_BYTES + 1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanDecision {
    StartNow,
    Queue,
    Combine,
}

impl PlanDecision {
    pub fn code(self) -> &'static str {
        match self {
            Self::StartNow => "start_now",
            Self::Queue => "queue",
            Self::Combine => "combine",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanReason {
    SlotReserved,
    PoolLimit,
    HostHeavyBuildLimit,
    AssignmentWait,
    AssignmentUnavailable,
}

impl PlanReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::SlotReserved => "slot_reserved",
            Self::PoolLimit => "pool_limit",
            Self::HostHeavyBuildLimit => "host_heavy_build_limit",
            Self::AssignmentWait => "assignment_wait",
            Self::AssignmentUnavailable => "assignment_unavailable",
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlanTask {
    pub key: String,
    pub role: Option<String>,
    pub importance: Option<String>,
    pub task_kind: String,
    pub author_family: Option<String>,
    pub resource_class: ResourceClass,
    pub host: String,
}

#[derive(Debug, Clone)]
pub struct PlanRequest {
    pub tasks: Vec<PlanTask>,
    pub available_models: Option<Vec<String>>,
}

fn text_field(task: &Map<String, Value>, name: &str) -> Result<Option<String>> {
    match task.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > MAX_TEXT_CHARACTERS {
                return Err(Error::value(format!("{name} must be at most {MAX_TEXT_CHARACTERS} characters")));
            }
            Ok(Some(trimmed.to_string()))
        }
        Some(_) => Err(Error::value(format!("{name} must be string"))),
    }
}

fn enum_field(task: &Map<String, Value>, name: &str, allowed: &[&str]) -> Result<Option<String>> {
    let Some(value) = text_field(task, name)? else {
        return Ok(None);
    };
    let normalized = value.to_lowercase();
    if allowed.contains(&normalized.as_str()) {
        Ok(Some(normalized))
    } else {
        Err(Error::value(format!("unsupported {name}: {value}")))
    }
}

impl PlanTask {
    fn from_value(value: &Value) -> Result<Self> {
        let task = value
            .as_object()
            .ok_or_else(|| Error::value("each task must be a JSON object"))?;
        if let Some(unknown) = task.keys().find(|key| !TASK_FIELDS.contains(&key.as_str())) {
            return Err(Error::value(format!(
                "unknown task field: {unknown}. Allowed: {}",
                TASK_FIELDS.join(", ")
            )));
        }
        let key = text_field(task, "key")?.ok_or_else(|| Error::value("each task needs a non-empty key"))?;
        let resource_class = match enum_field(task, "resource_class", &["subagent", "heavy_build"])? {
            Some(code) => ResourceClass::parse(&code).unwrap_or(ResourceClass::Subagent),
            None => ResourceClass::Subagent,
        };
        let author_family = text_field(task, "author_family")?;
        declared_author_family(&AssignmentFilters {
            author_family: author_family.as_deref(),
            ..AssignmentFilters::default()
        })?;
        Ok(Self {
            key,
            role: enum_field(task, "role", &PSTACK_ROLES)?,
            importance: enum_field(task, "importance", &IMPORTANCE_LEVELS)?,
            task_kind: enum_field(task, "task_kind", &TASK_KINDS)?.unwrap_or_else(|| "general".to_string()),
            author_family,
            resource_class,
            host: normalize_host(&text_field(task, "host")?.unwrap_or_default()),
        })
    }
}

impl PlanRequest {
    pub fn from_value(body: &Value) -> Result<Self> {
        let object = body
            .as_object()
            .ok_or_else(|| Error::value("plan arguments must be a JSON object"))?;
        if let Some(unknown) = object.keys().find(|key| !matches!(key.as_str(), "tasks" | "available_models")) {
            return Err(Error::value(format!("unknown parameter: {unknown}")));
        }
        let raw_tasks = object
            .get("tasks")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::value("tasks must be an array"))?;
        if raw_tasks.is_empty() || raw_tasks.len() > MAX_PLAN_TASKS {
            return Err(Error::value(format!("tasks must hold 1 to {MAX_PLAN_TASKS} entries")));
        }
        let tasks = raw_tasks.iter().map(PlanTask::from_value).collect::<Result<Vec<_>>>()?;
        let mut seen = HashSet::new();
        if let Some(duplicate) = tasks.iter().find(|task| !seen.insert(task.key.as_str())) {
            return Err(Error::value(format!("duplicate task key: {}", duplicate.key)));
        }
        let available_models = match object.get("available_models") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                if items.len() > MAX_AVAILABLE_MODELS {
                    return Err(Error::value(format!("available_models must hold at most {MAX_AVAILABLE_MODELS} entries")));
                }
                Some(
                    items
                        .iter()
                        .map(|item| {
                            item.as_str()
                                .map(|model| model.trim().to_string())
                                .ok_or_else(|| Error::value("available_models must hold strings"))
                        })
                        .collect::<Result<Vec<_>>>()?
                        .into_iter()
                        .filter(|model| !model.is_empty())
                        .map(|model| {
                            if model.chars().count() > MAX_TEXT_CHARACTERS {
                                Err(Error::value(format!(
                                    "available_models entries must be at most {MAX_TEXT_CHARACTERS} characters"
                                )))
                            } else {
                                Ok(model)
                            }
                        })
                        .collect::<Result<Vec<_>>>()?,
                )
            }
            Some(_) => return Err(Error::value("available_models must be array")),
        };
        Ok(Self { tasks, available_models })
    }
}

struct Placement {
    decision: PlanDecision,
    reason: PlanReason,
    combine_with: Option<String>,
    expires_at: Option<f64>,
}

impl Placement {
    fn queue(reason: PlanReason) -> Self {
        Self { decision: PlanDecision::Queue, reason, combine_with: None, expires_at: None }
    }
}

struct Occupancy {
    slots_by_pool: HashMap<String, i64>,
    heavy_builds_by_host: HashMap<String, i64>,
    combine_anchors: HashMap<(String, String), String>,
}

pub fn plan_batch(store: &Store, overview: &Value, request: &PlanRequest, now: f64) -> Result<Value> {
    let no_pools = Vec::new();
    let pools = overview.get("pools").and_then(Value::as_array).unwrap_or(&no_pools);
    let observed = crate::outcomes::load_cached(store, now);
    store.immediate(|connection| {
        expire_due(connection, now)?;
        let mut occupancy = Occupancy {
            slots_by_pool: slot_counts_by_pool(connection)?,
            heavy_builds_by_host: heavy_build_counts_by_host(connection)?,
            combine_anchors: HashMap::new(),
        };
        let mut entries = Vec::with_capacity(request.tasks.len());
        for task in &request.tasks {
            let evaluated = evaluate_route(
                overview,
                &RouteRequest {
                    task_kind: &task.task_kind,
                    role: task.role.as_deref(),
                    urgency: "normal",
                    importance: task.importance.as_deref(),
                },
                &AssignmentFilters {
                    author_family: task.author_family.as_deref(),
                    available_models: request.available_models.as_deref(),
                    require_independent_review: None,
                },
                observed.as_ref(),
                now,
            )?;
            Store::insert_route_decision(connection, &evaluated.decision_record(now))?;
            let placement = place_task(connection, pools, task, &evaluated, &mut occupancy, now)?;
            let mut entry = Map::new();
            entry.insert("key".to_string(), Value::from(task.key.as_str()));
            entry.insert("decision".to_string(), Value::from(placement.decision.code()));
            entry.insert("reason".to_string(), Value::from(placement.reason.code()));
            entry.insert("assignment".to_string(), evaluated.assignment.to_value());
            if let Some(expires_at) = placement.expires_at {
                entry.insert("reservation_expires_at".to_string(), Value::from(expires_at));
            }
            if let Some(anchor_key) = placement.combine_with {
                entry.insert("combine_with".to_string(), Value::from(anchor_key));
            }
            entries.push(Value::Object(entry));
        }
        Ok(json!({
            "plan": entries,
            "active_counts": active_counts(&occupancy),
            "limits": limits(pools),
            "heavy_builds": {
                "limit_per_host": HEAVY_BUILDS_PER_HOST,
                "active_by_host": occupancy.heavy_builds_by_host,
            },
        }))
    })
}

fn place_task(
    connection: &rusqlite::Connection,
    pools: &[Value],
    task: &PlanTask,
    evaluated: &crate::assignment::EvaluatedRoute,
    occupancy: &mut Occupancy,
    now: f64,
) -> Result<Placement> {
    let Some(target) = evaluated.assignment.decision.target() else {
        let reason = match evaluated.assignment.decision.code() {
            "wait" => PlanReason::AssignmentWait,
            _ => PlanReason::AssignmentUnavailable,
        };
        return Ok(Placement::queue(reason));
    };
    let pool_id = target.registration.pool_id;
    let pool_is_full = pool_concurrency_limit(pool_id, pools)
        .is_some_and(|limit| occupancy.slots_by_pool.get(pool_id).copied().unwrap_or(0) >= limit);
    let host_is_busy = task.resource_class == ResourceClass::HeavyBuild
        && occupancy.heavy_builds_by_host.get(&task.host).copied().unwrap_or(0) >= HEAVY_BUILDS_PER_HOST;
    let routine = evaluated.importance == "normal" && task.resource_class == ResourceClass::Subagent;
    let anchor_key = (evaluated.role.to_string(), pool_id.to_string());
    if host_is_busy {
        return Ok(Placement::queue(PlanReason::HostHeavyBuildLimit));
    }
    if pool_is_full {
        return Ok(match occupancy.combine_anchors.get(&anchor_key) {
            Some(anchor) if routine => Placement {
                decision: PlanDecision::Combine,
                reason: PlanReason::PoolLimit,
                combine_with: Some(anchor.clone()),
                expires_at: None,
            },
            _ => Placement::queue(PlanReason::PoolLimit),
        });
    }
    let expires_at = insert_planned(
        connection,
        &NewReservation {
            assignment_id: &evaluated.assignment.route_id,
            pool_id,
            model: target.model,
            role: evaluated.role,
            host: &task.host,
            resource_class: task.resource_class,
            owner_task_id: Some(&task.key),
            created_at: now,
        },
    )?;
    *occupancy.slots_by_pool.entry(pool_id.to_string()).or_insert(0) += 1;
    if task.resource_class == ResourceClass::HeavyBuild {
        *occupancy.heavy_builds_by_host.entry(task.host.clone()).or_insert(0) += 1;
    }
    if routine {
        occupancy.combine_anchors.entry(anchor_key).or_insert_with(|| task.key.clone());
    }
    Ok(Placement {
        decision: PlanDecision::StartNow,
        reason: PlanReason::SlotReserved,
        combine_with: None,
        expires_at: Some(expires_at),
    })
}

fn active_counts(occupancy: &Occupancy) -> Value {
    let mut counts = Map::new();
    for registration in &POOL_REGISTRY {
        let count = occupancy.slots_by_pool.get(registration.pool_id).copied().unwrap_or(0);
        counts.insert(registration.pool_id.to_string(), Value::from(count));
    }
    Value::Object(counts)
}

fn limits(pools: &[Value]) -> Value {
    let mut limits = Map::new();
    for registration in &POOL_REGISTRY {
        limits.insert(
            registration.pool_id.to_string(),
            pool_concurrency_limit(registration.pool_id, pools).map_or(Value::Null, Value::from),
        );
    }
    Value::Object(limits)
}

pub fn run_reserve(store: &Store, body: &Value, now: f64) -> Result<Value> {
    let object = body
        .as_object()
        .ok_or_else(|| Error::value("reserve arguments must be a JSON object"))?;
    if let Some(unknown) = object.keys().find(|key| !matches!(key.as_str(), "action" | "assignment_id")) {
        return Err(Error::value(format!("unknown parameter: {unknown}")));
    }
    let action = object
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::value("missing required parameter: action"))?;
    let event = ReservationEvent::parse_action(action)
        .ok_or_else(|| Error::value("action must be one of ['confirm', 'heartbeat', 'release']"))?;
    let assignment_id = object
        .get("assignment_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::value("missing required parameter: assignment_id"))?;
    Ok(store.apply_reservation_event(assignment_id, event, now)?.to_value())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worst_case_plan_body_fits_the_plan_body_limit() {
        let worst_text = "\u{1}".repeat(MAX_TEXT_CHARACTERS);
        let task = json!({
            "key": worst_text, "role": worst_text, "importance": worst_text, "task_kind": worst_text,
            "author_family": worst_text, "resource_class": worst_text, "host": worst_text,
        });
        let body = json!({
            "tasks": vec![task; MAX_PLAN_TASKS],
            "available_models": vec![worst_text.clone(); MAX_AVAILABLE_MODELS],
        })
        .to_string();
        assert!(body.len() <= MAX_PLAN_BODY_BYTES, "{} > {MAX_PLAN_BODY_BYTES}", body.len());
        assert!(body.len() * 10 > MAX_PLAN_BODY_BYTES * 9, "limit is not tight: {} vs {MAX_PLAN_BODY_BYTES}", body.len());
    }
}
