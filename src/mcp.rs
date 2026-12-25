use std::io::{BufRead, Write};
use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value};

use crate::collectors::{default_collector, CollectorFn};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::ipc;
use crate::assignment::{route_with_assignment, AssignmentFilters};
use crate::pacing::{RouteRequest, IMPORTANCE_LEVELS, PSTACK_ROLES, TASK_KINDS};
use crate::plan::{plan_batch, run_reserve, PlanRequest, MAX_PLAN_TASKS};
use crate::reservation::DEFAULT_HOST;
use crate::store::Store;
use crate::util::{
    display_value, finite, now_ts, parse_iso_timestamp, scrub_text, truncate_chars, truthy,
    truthy_optional,
};
use crate::VERSION;

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

pub struct McpContext {
    pub config: Config,
    pub store: Option<Arc<Store>>,
    pub collector: Arc<CollectorFn>,
    pub prefer_daemon: bool,
}

impl McpContext {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            store: None,
            collector: default_collector(),
            prefer_daemon: true,
        }
    }

    pub fn with_store(mut self, store: Arc<Store>) -> Self {
        self.store = Some(store);
        self.prefer_daemon = false;
        self
    }

    pub fn without_daemon(mut self) -> Self {
        self.prefer_daemon = false;
        self
    }

    pub fn with_collector(mut self, collector: Arc<CollectorFn>) -> Self {
        self.collector = collector;
        self
    }
}

pub fn tools() -> &'static Value {
    static TOOLS: OnceLock<Value> = OnceLock::new();
    TOOLS.get_or_init(|| {
        json!([
            {
                "name": "annona_status",
                "description": "Compact subscription quotas, weekly pace to <=10% left, 3 modes (BURN/STANDARD/ECONOMY), offload targets, and Colab CU.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "refresh": {"type": "boolean", "default": false},
                        "verbose": {"type": "boolean", "default": false}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "annona_route",
                "description": "Quality-first routing by pstack role and importance. Returns a ready-to-dispatch `assignment` (decision dispatch|wait|unavailable, target pool/driver/model/options, skill, fallback, route_id) plus pool mode, subagent bounds, and cross-provider offload. High/critical tasks stay on the best-fit model/pool under tight limits; only routine (normal) work offloads. Pass author_family to exclude the author's own model family from review roles, and available_models to limit targets to models the caller can dispatch.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_kind": {"type": "string", "enum": TASK_KINDS, "default": "general"},
                        "role": {"type": "string", "enum": PSTACK_ROLES},
                        "importance": {"type": "string", "enum": IMPORTANCE_LEVELS},
                        "urgency": {"type": "string", "enum": ["normal", "high"], "default": "normal"},
                        "author_family": {"type": "string", "description": "Model family of the work being reviewed: claude, gemini, grok or gpt. Also accepted: vendor names (anthropic, google, xai, openai, codex), a model id such as claude-sonnet-5-6, or an unambiguous driver kind or provider id such as claudeAgent or cursor. Any other value is rejected."},
                        "available_models": {"type": "array", "items": {"type": "string"}},
                        "require_independent_review": {"type": "boolean"},
                        "refresh": {"type": "boolean", "default": false},
                        "verbose": {"type": "boolean", "default": false}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "annona_plan",
                "description": "Plan a batch of tasks so parallel agents never exceed pool concurrency limits or stack heavy builds on one host. Routes each task like annona_route, then answers start_now (a 30-minute reservation is created, keyed by assignment.route_id), queue, or combine (merge a routine task into the earlier same-role, same-pool task named in combine_with). Counts reservations of every caller. Limits: antigravity-gemini 3, other pools their mode max_subagents (null = no cap), one heavy_build per host. Confirm each started task with annona_reserve.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tasks": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": MAX_PLAN_TASKS,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "key": {"type": "string", "minLength": 1},
                                    "role": {"type": "string", "enum": PSTACK_ROLES},
                                    "importance": {"type": "string", "enum": IMPORTANCE_LEVELS},
                                    "task_kind": {"type": "string", "enum": TASK_KINDS},
                                    "author_family": {"type": "string"},
                                    "resource_class": {"type": "string", "enum": ["subagent", "heavy_build"], "default": "subagent"},
                                    "host": {"type": "string", "default": DEFAULT_HOST}
                                },
                                "required": ["key"],
                                "additionalProperties": false
                            }
                        },
                        "available_models": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["tasks"],
                    "additionalProperties": false
                }
            },
            {
                "name": "annona_reserve",
                "description": "Manage a reservation made by annona_plan, addressed by assignment_id (the assignment.route_id). confirm: planned -> active when the task really starts. heartbeat: extend the 30-minute lease while the task runs. release: free the slot when the task ends. Repeating confirm or release returns the same state. An expired reservation (no heartbeat for 30 minutes) frees its slot and can no longer be confirmed or extended; plan again.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["confirm", "heartbeat", "release"]},
                        "assignment_id": {"type": "string", "minLength": 1}
                    },
                    "required": ["action", "assignment_id"],
                    "additionalProperties": false
                }
            },
            {
                "name": "annona_history",
                "description": "Historical weekly quota snapshots for a pool.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pool_id": {"type": "string", "default": ""},
                        "hours": {"type": "integer", "default": 168, "minimum": 1, "maximum": 840}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "annona_anchor",
                "description": "Set manual calibration anchor (used_pct and future ISO resets_at) for an unmetered pool.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pool_id": {"type": "string", "minLength": 1},
                        "used_pct": {"type": "number", "minimum": 0, "maximum": 100},
                        "resets_at": {"type": "string", "minLength": 1},
                        "note": {"type": "string", "default": ""}
                    },
                    "required": ["pool_id", "used_pct", "resets_at"],
                    "additionalProperties": false
                }
            },
            {
                "name": "annona_probe",
                "description": "Cooldown-protected live quota refresh (300s cooldown on claude-quota probe).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "provider": {"type": "string", "enum": ["all", "claude", "antigravity", "opencode"], "default": "all"}
                    },
                    "additionalProperties": false
                }
            }
        ])
    })
}

fn find_tool(name: &str) -> Option<&'static Value> {
    tools()
        .as_array()?
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
}

fn dump_compact(payload: &Value) -> Result<String> {
    Ok(serde_json::to_string(payload)?)
}

fn present(value: Option<&Value>) -> Option<&Value> {
    value.filter(|inner| !inner.is_null())
}

fn compact_pool(pool: &Value) -> Value {
    let pacing = pool.get("pacing").unwrap_or(&Value::Null);
    let policy = pacing.get("subagent_policy").unwrap_or(&Value::Null);
    let spend = pool.get("spend").unwrap_or(&Value::Null);
    let field = |source: &Value, key: &str| source.get(key).cloned().unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert("pool_id".to_string(), field(pool, "pool_id"));
    out.insert("operating_mode".to_string(), field(pacing, "operating_mode"));
    out.insert("mode".to_string(), field(pacing, "mode"));
    out.insert("can_dispatch".to_string(), field(pacing, "can_dispatch"));
    for key in [
        "used_pct",
        "remaining_pct",
        "gap_pct",
        "five_hour_used_pct",
        "minutes_to_5h_cap",
        "min_subagents",
        "max_subagents",
    ] {
        if let Some(value) = present(pacing.get(key)) {
            out.insert(key.to_string(), value.clone());
        }
    }
    if let Some(countdown) = pacing.get("countdown").filter(|value| truthy(value)) {
        if countdown.as_str() != Some("unknown") {
            out.insert("countdown".to_string(), countdown.clone());
        }
    }
    if let Some(wait) = pacing.get("wait_seconds").filter(|value| truthy(value)) {
        out.insert("wait_seconds".to_string(), wait.clone());
    }
    if truthy_optional(policy.get("consolidate_tasks")) {
        out.insert("consolidate_tasks".to_string(), Value::Bool(true));
    }
    if let Some(target) = policy.get("offload_to_pool").filter(|value| truthy(value)) {
        out.insert("offload_to_pool".to_string(), target.clone());
    }
    if let Some(error) = present(pool.get("error")) {
        out.insert("error".to_string(), error.clone());
    }
    if let Some(cost) = spend.get("cost_7d_usd").filter(|value| truthy(value)) {
        out.insert("cost_7d_usd".to_string(), cost.clone());
    }
    Value::Object(out)
}

pub fn compact_overview(overview: &Value) -> Value {
    let no_pools = Vec::new();
    let pools = overview
        .get("pools")
        .and_then(Value::as_array)
        .unwrap_or(&no_pools);
    let mut out = Map::new();
    out.insert(
        "summary".to_string(),
        overview.get("summary").cloned().unwrap_or(Value::Null),
    );
    out.insert(
        "pools".to_string(),
        Value::Array(pools.iter().map(compact_pool).collect()),
    );
    if let Some(colab) = overview.get("colab").filter(|value| truthy(value)) {
        out.insert("colab".to_string(), colab.clone());
    }
    if truthy_optional(overview.get("poll_in_progress")) {
        out.insert("poll_in_progress".to_string(), Value::Bool(true));
    }
    Value::Object(out)
}

fn compact_recommendation(recommended: &Value) -> Value {
    let field = |key: &str| recommended.get(key).cloned().unwrap_or(Value::Null);
    let consolidate = recommended
        .get("subagent_policy")
        .is_some_and(|policy| truthy_optional(policy.get("consolidate_tasks")));
    let models = if truthy_optional(recommended.get("models")) {
        field("models")
    } else {
        json!([])
    };
    let mut compacted = json!({
        "pool_id": field("pool_id"),
        "provider": field("provider"),
        "models": models,
        "operating_mode": field("operating_mode"),
        "mode": field("mode"),
        "can_dispatch": field("can_dispatch"),
        "remaining_pct": field("remaining_pct"),
        "gap_pct": field("gap_pct"),
        "min_subagents": field("min_subagents"),
        "max_subagents": field("max_subagents"),
        "model_fit": field("model_fit"),
        "consolidate_tasks": consolidate,
        "wait_seconds": recommended.get("wait_seconds").cloned().unwrap_or(Value::from(0)),
    });
    if let (Some(observed), Some(object)) = (recommended.get("observed_outcomes"), compacted.as_object_mut()) {
        object.insert("observed_outcomes".to_string(), observed.clone());
    }
    compacted
}

pub fn compact_route(route: &Value) -> Value {
    let recommended = route
        .get("recommended")
        .filter(|value| value.is_object())
        .map(compact_recommendation)
        .unwrap_or(Value::Null);
    let alternatives: Vec<Value> = route
        .get("candidates")
        .and_then(Value::as_array)
        .map(|candidates| {
            candidates
                .iter()
                .skip(1)
                .map(|candidate| {
                    let field = |key: &str| candidate.get(key).cloned().unwrap_or(Value::Null);
                    let mut alternative = json!({
                        "pool_id": field("pool_id"),
                        "operating_mode": field("operating_mode"),
                        "remaining_pct": field("remaining_pct"),
                        "can_dispatch": field("can_dispatch"),
                        "model_fit": field("model_fit"),
                    });
                    if let (Some(observed), Some(object)) = (candidate.get("observed_outcomes"), alternative.as_object_mut()) {
                        object.insert("observed_outcomes".to_string(), observed.clone());
                    }
                    alternative
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = Map::new();
    for key in [
        "role",
        "task_kind",
        "pstack_model",
        "recommended_models",
        "importance",
        "quality_priority",
        "operating_mode",
    ] {
        out.insert(key.to_string(), route.get(key).cloned().unwrap_or(Value::Null));
    }
    out.insert("recommended".to_string(), recommended);
    if let Some(assignment) = route.get("assignment").filter(|value| value.is_object()) {
        out.insert("assignment".to_string(), assignment.clone());
    }
    let flagged = |key: &str| route.get(key).is_some_and(truthy);
    if flagged("quality_hold") {
        out.insert("quality_hold".to_string(), Value::Bool(true));
    }
    if let Some(from) = route.get("offloaded_from").filter(|value| truthy(value)) {
        out.insert("offloaded_from".to_string(), from.clone());
        out.insert(
            "offload_reason".to_string(),
            route.get("offload_reason").cloned().unwrap_or(Value::Null),
        );
    }
    if flagged("offload_suppressed") {
        out.insert("offload_suppressed".to_string(), Value::Bool(true));
        out.insert(
            "offload_suppressed_reason".to_string(),
            route.get("offload_suppressed_reason").cloned().unwrap_or(Value::Null),
        );
    }
    if flagged("offload_suppressed") || flagged("quality_hold") {
        out.insert(
            "routing_guidance".to_string(),
            route.get("routing_guidance").cloned().unwrap_or(Value::Null),
        );
    }
    if let Some(split) = route
        .get("swarm_split")
        .filter(|value| value.as_object().is_some_and(|object| !object.is_empty()))
    {
        out.insert("swarm_split".to_string(), split.clone());
    }
    if let Some(global_split) = route
        .get("swarm_split_global")
        .filter(|value| value.as_object().is_some_and(|object| !object.is_empty()) && route.get("swarm_split") != Some(*value))
    {
        out.insert("swarm_split_global".to_string(), global_split.clone());
    }
    if !alternatives.is_empty() {
        out.insert("alternatives".to_string(), Value::Array(alternatives));
    }
    Value::Object(out)
}

fn enum_repr(options: &[Value]) -> String {
    let items: Vec<String> = options
        .iter()
        .map(|option| format!("'{}'", option.as_str().unwrap_or("")))
        .collect();
    format!("[{}]", items.join(", "))
}

fn check_bounds(name: &str, value: f64, spec: &Value) -> std::result::Result<(), String> {
    if let Some(minimum) = spec.get("minimum").and_then(Value::as_f64) {
        if value < minimum {
            return Err(format!("{name} must be >= {}", display_value(&spec["minimum"])));
        }
    }
    if let Some(maximum) = spec.get("maximum").and_then(Value::as_f64) {
        if value > maximum {
            return Err(format!("{name} must be <= {}", display_value(&spec["maximum"])));
        }
    }
    Ok(())
}

fn validate_value(name: &str, value: &Value, spec: &Value) -> std::result::Result<Value, String> {
    match spec.get("type").and_then(Value::as_str) {
        Some("boolean") => {
            if !value.is_boolean() {
                return Err(format!("{name} must be boolean"));
            }
            Ok(value.clone())
        }
        Some("integer") => {
            let integer = match value {
                Value::Number(number) if number.is_i64() || number.is_u64() => number.as_i64(),
                Value::Number(number) => number
                    .as_f64()
                    .filter(|float| float.is_finite() && float.fract() == 0.0)
                    .map(|float| float as i64),
                _ => None,
            };
            let Some(integer) = integer else {
                return Err(format!("{name} must be integer"));
            };
            check_bounds(name, integer as f64, spec)?;
            Ok(Value::from(integer))
        }
        Some("number") => {
            let number = match value {
                Value::Number(number) => number.as_f64().and_then(finite),
                _ => None,
            };
            let Some(number) = number else {
                return Err(format!("{name} must be finite number"));
            };
            check_bounds(name, number, spec)?;
            Ok(Value::from(number))
        }
        Some("array") => {
            let Some(items) = value.as_array() else {
                return Err(format!("{name} must be array"));
            };
            let item_spec = spec.get("items").cloned().unwrap_or(Value::Null);
            let cleaned: std::result::Result<Vec<Value>, String> = items
                .iter()
                .map(|item| validate_value(&format!("{name} item"), item, &item_spec))
                .collect();
            Ok(Value::Array(cleaned?))
        }
        Some("string") => {
            let Some(text) = value.as_str() else {
                return Err(format!("{name} must be string"));
            };
            let min_length = spec.get("minLength").and_then(Value::as_u64).unwrap_or(0);
            if min_length > 0 && (text.trim().chars().count() as u64) < min_length {
                return Err(format!("{name} must be non-empty"));
            }
            if let Some(options) = spec.get("enum").and_then(Value::as_array) {
                if !options.iter().any(|option| option.as_str() == Some(text)) {
                    return Err(format!("{name} must be one of {}", enum_repr(options)));
                }
            }
            Ok(value.clone())
        }
        _ => Ok(value.clone()),
    }
}

pub fn validate_args(tool: &Value, raw_args: &Value) -> std::result::Result<Map<String, Value>, String> {
    let Some(arguments) = raw_args.as_object() else {
        return Err("arguments must be a JSON object".to_string());
    };
    let schema = &tool["inputSchema"];
    let empty = Map::new();
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut unknown: Vec<&str> = arguments
        .keys()
        .map(String::as_str)
        .filter(|key| !properties.contains_key(*key))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        let mut allowed: Vec<&str> = properties.keys().map(String::as_str).collect();
        allowed.sort_unstable();
        return Err(format!(
            "unknown parameter(s): {}. Allowed: {}",
            unknown.join(", "),
            allowed.join(", ")
        ));
    }
    for name in &required {
        if arguments.get(*name).is_none_or(Value::is_null) {
            return Err(format!("missing required parameter: {name}"));
        }
    }
    let mut cleaned = Map::new();
    for (key, value) in arguments {
        if value.is_null() && !required.contains(&key.as_str()) {
            continue;
        }
        cleaned.insert(key.clone(), validate_value(key, value, &properties[key])?);
    }
    Ok(cleaned)
}

fn text_result(data: &Value) -> Result<Value> {
    Ok(json!({"content": [{"type": "text", "text": dump_compact(data)?}]}))
}

fn flag(arguments: &Map<String, Value>, key: &str) -> bool {
    arguments.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn text_argument<'a>(arguments: &'a Map<String, Value>, key: &str, default: &'a str) -> &'a str {
    arguments.get(key).and_then(Value::as_str).unwrap_or(default)
}

fn optional_text_argument<'a>(arguments: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    arguments.get(key).and_then(Value::as_str)
}

fn optional_text_list_argument(arguments: &Map<String, Value>, key: &str) -> Option<Vec<String>> {
    arguments.get(key).and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(|item| item.trim().to_string())
            .filter(|item| !item.is_empty())
            .collect()
    })
}

fn current_overview(context: &McpContext, store: &Store, refresh: bool) -> Result<Value> {
    if !refresh {
        if let Some(cached) = store.load_latest_overview()? {
            return Ok(cached);
        }
    }
    (context.collector)(&context.config, store, false)
}

fn run_probe(context: &McpContext, store: &Store, provider: &str) -> Result<Value> {
    let want_claude = matches!(provider, "all" | "claude");
    let mut claim = None;
    if want_claude {
        let outcome = store.claim_probe("claude", context.config.probe_cooldown_sec)?;
        if !outcome.allowed {
            let cached = match store.load_latest_overview()? {
                Some(cached) => cached,
                None => (context.collector)(&context.config, store, false)?,
            };
            return Ok(json!({
                "status": "cooldown",
                "cooldown_remaining_sec": outcome.wait_sec,
                "overview": compact_overview(&cached),
            }));
        }
        claim = Some(outcome);
    }
    match (context.collector)(&context.config, store, want_claude) {
        Ok(overview) => Ok(json!({"status": "ok", "overview": compact_overview(&overview)})),
        Err(error) => {
            if let Some(outcome) = claim {
                let _ = store.restore_probe("claude", outcome.previous_ts, outcome.claimed_ts);
            }
            Err(error)
        }
    }
}

fn run_anchor(context: &McpContext, store: &Store, arguments: &Map<String, Value>) -> Result<Value> {
    let resets_at = parse_iso_timestamp(arguments.get("resets_at"))
        .filter(|resets_at| *resets_at > now_ts())
        .ok_or_else(|| Error::value("resets_at must be a future ISO-8601 timestamp"))?;
    let pool_id = text_argument(arguments, "pool_id", "").trim().to_string();
    let used_pct = arguments.get("used_pct").and_then(Value::as_f64).unwrap_or(0.0);
    let note = truncate_chars(text_argument(arguments, "note", ""), 200);
    let anchor = store.set_anchor(&pool_id, used_pct, resets_at, &note)?;
    let overview = (context.collector)(&context.config, store, false)?;
    Ok(json!({"anchor": anchor, "overview": compact_overview(&overview)}))
}

fn execute_tool(context: &McpContext, store: &Store, name: &str, arguments: &Map<String, Value>) -> Result<Value> {
    match name {
        "annona_status" => {
            let raw = current_overview(context, store, flag(arguments, "refresh"))?;
            Ok(if flag(arguments, "verbose") { raw } else { compact_overview(&raw) })
        }
        "annona_route" => {
            let overview = current_overview(context, store, flag(arguments, "refresh"))?;
            let available_models = optional_text_list_argument(arguments, "available_models");
            let route = route_with_assignment(
                store,
                &overview,
                &RouteRequest {
                    task_kind: text_argument(arguments, "task_kind", "general"),
                    role: optional_text_argument(arguments, "role"),
                    urgency: text_argument(arguments, "urgency", "normal"),
                    importance: optional_text_argument(arguments, "importance"),
                },
                &AssignmentFilters {
                    author_family: optional_text_argument(arguments, "author_family"),
                    available_models: available_models.as_deref(),
                    require_independent_review: arguments
                        .get("require_independent_review")
                        .and_then(Value::as_bool),
                },
            )?;
            Ok(if flag(arguments, "verbose") { route } else { compact_route(&route) })
        }
        "annona_plan" => {
            let request = PlanRequest::from_value(&Value::Object(arguments.clone()))?;
            let overview = current_overview(context, store, false)?;
            plan_batch(store, &overview, &request, now_ts())
        }
        "annona_reserve" => run_reserve(store, &Value::Object(arguments.clone()), now_ts()),
        "annona_history" => {
            let pool_id = text_argument(arguments, "pool_id", "").trim().to_string();
            let hours = arguments.get("hours").and_then(Value::as_i64).unwrap_or(168);
            let points = store.history(&pool_id, hours, 500)?;
            Ok(json!({
                "pool_id": if pool_id.is_empty() { Value::Null } else { Value::from(pool_id) },
                "hours": hours,
                "count": points.len(),
                "points": points,
            }))
        }
        "annona_anchor" => run_anchor(context, store, arguments),
        "annona_probe" => run_probe(context, store, text_argument(arguments, "provider", "all")),
        other => Err(Error::value(format!("unknown tool: {other}"))),
    }
}

fn daemon_tool(context: &McpContext, name: &str, arguments: &Map<String, Value>) -> Result<Option<Value>> {
    let socket = context.config.socket_path();
    let verbose = flag(arguments, "verbose");
    let compact_suffix = if verbose { "" } else { "&compact=1" };
    match name {
        "annona_status" => {
            let target = match (flag(arguments, "refresh"), verbose) {
                (true, true) => "/api/status?refresh=1",
                (true, false) => "/api/status?refresh=1&compact=1",
                (false, true) => "/api/status",
                (false, false) => "/api/status?compact=1",
            };
            ipc::get_json(&socket, target)
        }
        "annona_route" => {
            if flag(arguments, "refresh")
                && ipc::get_json(&socket, "/api/status?refresh=1&compact=1")?.is_none()
            {
                return Ok(None);
            }
            let mut target = format!(
                "/api/route?task_kind={}&urgency={}",
                ipc::encode_query_component(text_argument(arguments, "task_kind", "general")),
                ipc::encode_query_component(text_argument(arguments, "urgency", "normal")),
            );
            for key in ["role", "importance", "author_family"] {
                if let Some(value) = optional_text_argument(arguments, key) {
                    target.push_str(&format!("&{key}={}", ipc::encode_query_component(value)));
                }
            }
            if let Some(models) = optional_text_list_argument(arguments, "available_models") {
                target.push_str(&format!(
                    "&available_models={}",
                    ipc::encode_query_component(&models.join(","))
                ));
            }
            if let Some(required) = arguments.get("require_independent_review").and_then(Value::as_bool) {
                target.push_str(&format!("&require_independent_review={required}"));
            }
            target.push_str(compact_suffix);
            ipc::get_json(&socket, &target)
        }
        "annona_plan" => ipc::post_json(&socket, "/api/plan", &Value::Object(arguments.clone())),
        "annona_reserve" => ipc::post_json(&socket, "/api/reserve", &Value::Object(arguments.clone())),
        "annona_history" => {
            let hours = arguments.get("hours").and_then(Value::as_i64).unwrap_or(168);
            let target = format!(
                "/api/history?pool_id={}&hours={hours}",
                ipc::encode_query_component(text_argument(arguments, "pool_id", "").trim()),
            );
            ipc::get_json(&socket, &target)
        }
        "annona_probe" => {
            let body = json!({"provider": text_argument(arguments, "provider", "all")});
            ipc::post_json(&socket, "/api/probe?compact=1", &body)
        }
        "annona_anchor" => {
            let body = json!({
                "pool_id": text_argument(arguments, "pool_id", "").trim(),
                "used_pct": arguments.get("used_pct").cloned().unwrap_or(Value::Null),
                "resets_at": arguments.get("resets_at").cloned().unwrap_or(Value::Null),
                "note": text_argument(arguments, "note", ""),
            });
            ipc::post_json(&socket, "/api/anchor?compact=1", &body)
        }
        _ => Ok(None),
    }
}

pub fn call_tool(context: &McpContext, name: &Value, arguments: &Value) -> Result<Value> {
    let tool = name
        .as_str()
        .and_then(find_tool)
        .ok_or_else(|| Error::value(format!("unknown tool: {}", display_value(name))))?;
    let validated = validate_args(tool, arguments).map_err(Error::value)?;
    let tool_name = name.as_str().unwrap_or("");
    if context.prefer_daemon {
        if let Some(data) = daemon_tool(context, tool_name, &validated)? {
            return text_result(&data);
        }
    }
    let data = match &context.store {
        Some(store) => execute_tool(context, store, tool_name, &validated)?,
        None => {
            let store = Store::open(&context.config.db_path())?;
            execute_tool(context, &store, tool_name, &validated)?
        }
    };
    text_result(&data)
}

fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn handle_tools_call(message: &Value, id: &Value, context: &McpContext) -> Value {
    let raw_params = message.get("params").filter(|value| !value.is_null());
    if raw_params.is_some_and(|params| !params.is_object()) {
        return error_response(id, -32602, "Invalid params");
    }
    let no_params = Value::Null;
    let params = raw_params.unwrap_or(&no_params);
    let name = params.get("name").cloned().unwrap_or_else(|| Value::from(""));
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(arguments) => arguments.clone(),
    };
    match call_tool(context, &name, &arguments) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{"type": "text", "text": format!("Error: {}", scrub_text(&error.describe()))}],
                "isError": true,
            },
        }),
    }
}

pub fn handle_request(message: &Value, context: &McpContext) -> Option<Value> {
    if !message.is_object() {
        return Some(error_response(&Value::Null, -32600, "Invalid Request"));
    }
    let method = message.get("method");
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    match method.and_then(Value::as_str) {
        Some("notifications/initialized") => return None,
        Some("ping") => return Some(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        Some("initialize") => {
            let raw_params = message.get("params").filter(|value| !value.is_null());
            if raw_params.is_some_and(|params| !params.is_object()) {
                return Some(error_response(&id, -32602, "Invalid params"));
            }
            let requested = raw_params
                .and_then(|params| params.get("protocolVersion"))
                .filter(|value| truthy(value))
                .cloned()
                .unwrap_or_else(|| Value::from(DEFAULT_PROTOCOL_VERSION));
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": requested,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "annona", "version": VERSION},
                },
            }));
        }
        Some("tools/list") => {
            return Some(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools()}}));
        }
        Some("tools/call") => return Some(handle_tools_call(message, &id, context)),
        _ => {}
    }
    if id.is_null() {
        return None;
    }
    let shown = method.map_or_else(|| "None".to_string(), display_value);
    Some(error_response(&id, -32601, &format!("Method not found: {shown}")))
}

pub fn run_stdio(context: &McpContext) -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let stdout = std::io::stdout();
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        if reader.read_until(b'\n', &mut buffer)? == 0 {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(line) {
            Ok(message) => handle_request(&message, context),
            Err(_) => Some(error_response(&Value::Null, -32700, "Parse error")),
        };
        if let Some(response) = response {
            let mut handle = stdout.lock();
            writeln!(handle, "{}", serde_json::to_string(&response)?)?;
            handle.flush()?;
        }
    }
}
