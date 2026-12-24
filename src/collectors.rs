use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use serde_json::{json, Map, Value};

use crate::config::Config;
use crate::error::Result;
use crate::httpclient;
use crate::pacing::{apply_cross_provider_offload, compute_swarm_split, evaluate_pool_pacing, PacingInput};
use crate::process::{run_command, CommandResult};
use crate::store::Store;
use crate::util::{
    display_or, finite_float, now_ts, optional_number, parse_iso_timestamp, round_to, safe_int,
    scrub_text, truthy_optional, which,
};
use crate::VERSION;

pub type CollectorFn = dyn Fn(&Config, &Store, bool) -> Result<Value> + Send + Sync;

pub fn default_collector() -> Arc<CollectorFn> {
    Arc::new(collect_overview)
}

const FIVE_HOUR_BURN_WINDOW_MINUTES: f64 = 45.0;

pub const CLAUDE_MODELS: [&str; 4] = [
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-fable-5-2",
    "claude-haiku-5-5",
];
pub const GEMINI_MODELS: [&str; 5] = [
    "gemini-4-neon",
    "gemini-helium",
    "gemini-4-carbon",
    "gemini-4-hydrogen",
    "gemini-pro-orchestrator-neon",
];
const CLAUDE_QUOTA_TIMEOUT_SEC: u64 = 35;
pub const THIRD_PARTY_MODELS: [&str; 2] = ["claude-opus-5-5", "claude-sonnet-5-5"];

fn slugify_group_name(name: &str) -> String {
    let lowered = name.to_lowercase();
    let mut slug = String::new();
    let mut pending_separator = false;
    for character in lowered.chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            if pending_separator && !slug.is_empty() {
                slug.push('-');
            }
            pending_separator = false;
            slug.push(character);
        } else {
            pending_separator = true;
        }
    }
    let truncated: String = slug.chars().take(32).collect();
    let trimmed = truncated.trim_matches('-');
    if trimmed.is_empty() {
        "other".to_string()
    } else {
        trimmed.to_string()
    }
}

fn run_json_command(argv: &[String], timeout_sec: u64) -> std::result::Result<Value, String> {
    let outcome = run_command(argv, Duration::from_secs(timeout_sec));
    let (code, stdout, stderr) = match outcome {
        CommandResult::NotFound => return Err(format!("binary not found: {}", argv[0])),
        CommandResult::TimedOut => return Err(format!("command timed out after {timeout_sec}s")),
        CommandResult::Failed(message) => return Err(scrub_text(&message)),
        CommandResult::Finished { code, stdout, stderr } => (code, stdout, stderr),
    };
    let raw = stdout.trim().to_string();
    if code != 0 {
        let detail = if stderr.is_empty() { raw } else { stderr };
        let detail = if detail.is_empty() {
            format!("exit code {code}")
        } else {
            detail
        };
        return Err(scrub_text(&detail));
    }
    if raw.is_empty() {
        return Err("empty output".to_string());
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(data) if data.is_object() => Ok(data),
        Ok(_) => Err("non-object JSON".to_string()),
        Err(_) => raw
            .lines()
            .rev()
            .map(str::trim)
            .filter(|line| line.starts_with('{') && line.ends_with('}'))
            .find_map(|line| serde_json::from_str::<Value>(line).ok().filter(Value::is_object))
            .ok_or_else(|| "failed to parse JSON output".to_string()),
    }
}

fn unavailable_pool(
    pool_id: &str,
    label: &str,
    provider: &str,
    models: &[&str],
    source: &str,
    error: Option<String>,
) -> Value {
    json!({
        "pool_id": pool_id,
        "label": label,
        "provider": provider,
        "models": models,
        "ok": false,
        "source": source,
        "confidence": "unavailable",
        "error": error,
        "used_pct": Value::Null,
        "resets_at": Value::Null,
        "five_hour_used_pct": Value::Null,
        "five_hour_resets_at": Value::Null,
    })
}

struct ExpirableWindow {
    used_pct: Option<f64>,
    resets_at: Option<f64>,
    elapsed: bool,
}

fn expire_window(used_pct: Option<f64>, resets_at: Option<f64>, flagged_elapsed: bool, now: f64) -> ExpirableWindow {
    let elapsed = flagged_elapsed || resets_at.is_some_and(|reset| reset <= now);
    if elapsed {
        ExpirableWindow {
            used_pct: Some(0.0),
            resets_at: None,
            elapsed: true,
        }
    } else {
        ExpirableWindow {
            used_pct,
            resets_at,
            elapsed: false,
        }
    }
}

fn read_claude_quota(config: &Config, subcommand: &str) -> std::result::Result<Value, String> {
    let argv = [config.claude_quota_bin.as_str(), subcommand, "--json"].map(str::to_string);
    run_json_command(&argv, CLAUDE_QUOTA_TIMEOUT_SEC)
}

pub fn claude_observation_is_outdated(overview: &Value, max_age_sec: u64, now: f64) -> bool {
    let claude = overview
        .get("pools")
        .and_then(Value::as_array)
        .and_then(|pools| pools.iter().find(|pool| pool["pool_id"] == "claude"));
    let Some(claude) = claude.filter(|pool| pool["claude_used_recently"] == true) else {
        return false;
    };
    finite_float(claude.get("observed_at")).is_none_or(|observed_at| now - observed_at >= max_age_sec as f64)
}

pub fn collect_claude(config: &Config, live_probe: bool) -> Value {
    let probed = live_probe.then(|| read_claude_quota(config, "probe")).and_then(std::result::Result::ok);
    let subcommand = if probed.is_some() { "probe" } else { "status" };
    let probe_failure = (live_probe && probed.is_none()).then_some("live probe failed; showing the last observation");
    let data = match probed.map_or_else(|| read_claude_quota(config, "status"), Ok) {
        Ok(data) => data,
        Err(error) => {
            return unavailable_pool(
                "claude",
                "Claude Code",
                "claude",
                &CLAUDE_MODELS,
                "claude-quota",
                Some(error),
            )
        }
    };
    let now = now_ts();
    let empty = Value::Null;
    let seven = data.get("seven_day").filter(|value| value.is_object()).unwrap_or(&empty);
    let five = data.get("five_hour").filter(|value| value.is_object()).unwrap_or(&empty);
    let weekly = expire_window(
        finite_float(seven.get("used_percentage")),
        parse_iso_timestamp(seven.get("resets_at")),
        truthy_optional(seven.get("reset_elapsed")),
        now,
    );
    let five_hour = expire_window(
        finite_float(five.get("used_percentage")),
        parse_iso_timestamp(five.get("resets_at")),
        truthy_optional(five.get("reset_elapsed")),
        now,
    );
    let local_usage = data
        .get("local_usage_24h")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    json!({
        "pool_id": "claude",
        "label": "Claude Code",
        "provider": "claude",
        "models": CLAUDE_MODELS,
        "ok": true,
        "source": format!("claude-quota:{}", display_or(seven.get("source"), subcommand)),
        "confidence": if weekly.used_pct.is_some() { "exact_cli" } else { "unavailable" },
        "error": probe_failure,
        "used_pct": optional_number(weekly.used_pct),
        "resets_at": optional_number(weekly.resets_at),
        "weekly_reset_elapsed": weekly.elapsed,
        "five_hour_used_pct": optional_number(five_hour.used_pct),
        "five_hour_resets_at": optional_number(five_hour.resets_at),
        "observed_at": optional_number(parse_iso_timestamp(seven.get("observed_at"))),
        "claude_used_recently": truthy_optional(data.get("local_usage_5h")),
        "local_usage_24h": local_usage,
    })
}

fn find_bucket<'a>(buckets: &'a [Value], window: &str) -> Option<&'a Value> {
    buckets
        .iter()
        .find(|bucket| bucket.is_object() && bucket.get("window").and_then(Value::as_str) == Some(window))
}

struct AgyWindow {
    used_pct: Option<f64>,
    resets_at: Option<f64>,
    elapsed: bool,
}

fn parse_agy_window(bucket: Option<&Value>, now: f64) -> AgyWindow {
    let remaining = bucket.and_then(|value| finite_float(value.get("remaining_fraction")));
    let Some(remaining) = remaining else {
        return AgyWindow {
            used_pct: None,
            resets_at: None,
            elapsed: false,
        };
    };
    let used_pct = round_to((1.0 - remaining.clamp(0.0, 1.0)) * 100.0, 2);
    let resets_at = parse_iso_timestamp(bucket.and_then(|value| value.get("reset_time")));
    if resets_at.is_some_and(|reset| reset <= now) {
        return AgyWindow {
            used_pct: Some(0.0),
            resets_at: None,
            elapsed: true,
        };
    }
    AgyWindow {
        used_pct: Some(used_pct),
        resets_at,
        elapsed: false,
    }
}

fn agy_pool_identity(group_name: &str) -> (String, String, Vec<&'static str>) {
    let lowered = group_name.to_lowercase();
    if lowered.contains("gemini") {
        (
            "antigravity-gemini".to_string(),
            "Antigravity · Gemini".to_string(),
            GEMINI_MODELS.to_vec(),
        )
    } else if lowered.contains("claude") || lowered.contains("gpt") {
        (
            "antigravity-3p".to_string(),
            "Antigravity · Claude/GPT".to_string(),
            THIRD_PARTY_MODELS.to_vec(),
        )
    } else {
        let label = if group_name.is_empty() {
            "Antigravity · Other".to_string()
        } else {
            format!("Antigravity · {group_name}")
        };
        (format!("antigravity-{}", slugify_group_name(group_name)), label, Vec::new())
    }
}

pub fn parse_agy_usage_payload(data: &Value, now: Option<f64>) -> Vec<Value> {
    let groups = data
        .get("command")
        .and_then(|command| command.get("data"))
        .and_then(|command_data| command_data.get("groups"))
        .and_then(Value::as_array);
    let Some(groups) = groups else {
        return Vec::new();
    };
    let now = now.unwrap_or_else(now_ts);
    let mut seen_ids: Vec<String> = Vec::new();
    let mut pools = Vec::new();
    for group in groups.iter().filter(|group| group.is_object()) {
        let group_name = display_or(group.get("name"), "");
        let no_buckets = Vec::new();
        let buckets = group
            .get("buckets")
            .and_then(Value::as_array)
            .unwrap_or(&no_buckets);
        let weekly = parse_agy_window(find_bucket(buckets, "weekly"), now);
        let five_hour = parse_agy_window(find_bucket(buckets, "5h"), now);
        let (base_id, label, models) = agy_pool_identity(&group_name);
        let mut pool_id = base_id.clone();
        let mut suffix = 2;
        while seen_ids.contains(&pool_id) {
            pool_id = format!("{base_id}-{suffix}");
            suffix += 1;
        }
        seen_ids.push(pool_id.clone());
        let has_weekly = weekly.used_pct.is_some();
        pools.push(json!({
            "pool_id": pool_id,
            "label": label,
            "provider": "antigravity",
            "models": models,
            "ok": has_weekly,
            "source": "agy-usage-json",
            "confidence": if has_weekly { "exact_cli" } else { "unavailable" },
            "error": if has_weekly { Value::Null } else { Value::from("missing weekly bucket") },
            "used_pct": optional_number(weekly.used_pct),
            "resets_at": optional_number(weekly.resets_at),
            "weekly_reset_elapsed": weekly.elapsed,
            "five_hour_used_pct": optional_number(five_hour.used_pct),
            "five_hour_resets_at": optional_number(five_hour.resets_at),
        }));
    }
    pools
}

pub fn collect_antigravity(config: &Config, now: Option<f64>) -> Vec<Value> {
    let argv = vec![config.agy_bin.clone(), "usage".to_string(), "--json".to_string()];
    let gemini_failure = |models: &[&str], error: Option<String>| {
        vec![unavailable_pool(
            "antigravity-gemini",
            "Antigravity · Gemini",
            "antigravity",
            models,
            "agy-usage-json",
            error,
        )]
    };
    match run_json_command(&argv, 20) {
        Err(error) => gemini_failure(&GEMINI_MODELS[..4], Some(error)),
        Ok(data) => {
            let parsed = parse_agy_usage_payload(&data, now);
            if parsed.is_empty() {
                gemini_failure(&GEMINI_MODELS[..2], Some("unexpected agy usage JSON shape".to_string()))
            } else {
                parsed
            }
        }
    }
}

pub fn collect_cursor_grok(spend_summary: &Value, anchor: Option<&Value>, now: Option<f64>) -> Value {
    let pool_spend = spend_summary
        .get("by_pool")
        .and_then(|by_pool| by_pool.get("cursor-grok"))
        .unwrap_or(&Value::Null);
    let rounded = |key: &str| round_to(finite_float(pool_spend.get(key)).unwrap_or(0.0), 2);
    let now = now.unwrap_or_else(now_ts);
    let anchor_reset = anchor.and_then(|value| finite_float(value.get("resets_at")));
    let anchor_used = anchor.and_then(|value| finite_float(value.get("used_pct")));
    let anchored = match (anchor_reset, anchor_used) {
        (Some(reset), Some(used)) if reset > now => Some((used, reset)),
        _ => None,
    };
    json!({
        "pool_id": "cursor-grok",
        "label": "Grok Build / Cursor",
        "provider": "cursor",
        "models": ["grok-4.7", "grok-4.6", "composer-2.5"],
        "ok": true,
        "source": if anchored.is_some() { "anchored" } else { "t3-local-cache" },
        "confidence": if anchored.is_some() { "anchored_manual" } else { "tokens_only" },
        "error": Value::Null,
        "used_pct": optional_number(anchored.map(|(used, _)| used)),
        "resets_at": optional_number(anchored.map(|(_, reset)| reset)),
        "five_hour_used_pct": Value::Null,
        "five_hour_resets_at": Value::Null,
        "spend": {
            "cost_7d_usd": rounded("cost_7d_usd"),
            "cost_24h_usd": rounded("cost_24h_usd"),
            "cache_savings_7d_usd": rounded("cache_savings_7d_usd"),
            "records_7d": safe_int(pool_spend.get("records_7d"), 0),
        },
    })
}

pub fn collect_opencode(config: &Config) -> Value {
    let argv = vec![
        config.opencode_bin.clone(),
        "stats".to_string(),
        "--days".to_string(),
        "7".to_string(),
        "--json".to_string(),
    ];
    let outcome = run_json_command(&argv, 15);
    let (activity, error) = match &outcome {
        Ok(data) => {
            let tokens = data.get("tokens").filter(|value| value.is_object()).unwrap_or(&Value::Null);
            (
                json!({
                    "sessions": safe_int(data.get("sessions"), 0),
                    "prompts": safe_int(data.get("prompts"), 0),
                    "input_tokens": safe_int(tokens.get("input"), 0),
                    "output_tokens": safe_int(tokens.get("output"), 0),
                    "reasoning_tokens": safe_int(tokens.get("reasoning"), 0),
                }),
                Value::Null,
            )
        }
        Err(message) => (Value::Null, Value::from(message.clone())),
    };
    let ok = outcome.is_ok();
    json!({
        "pool_id": "opencode",
        "label": "OpenCode",
        "provider": "opencode",
        "models": ["opencode-go"],
        "ok": ok,
        "source": "opencode-stats-json",
        "confidence": if ok { "tokens_only" } else { "unavailable" },
        "error": error,
        "used_pct": Value::Null,
        "resets_at": Value::Null,
        "five_hour_used_pct": Value::Null,
        "five_hour_resets_at": Value::Null,
        "activity_7d": activity,
    })
}

#[derive(Default)]
struct SpendEntry {
    cost_7d: f64,
    cost_24h: f64,
    cache_savings_7d: f64,
    records_7d: i64,
    models: Vec<(String, f64)>,
}

impl SpendEntry {
    fn add(&mut self, cost: f64, savings: f64, records: i64, model: &str, is_today: bool) {
        self.cost_7d += cost;
        self.cache_savings_7d += savings;
        self.records_7d += records;
        match self.models.iter_mut().find(|(name, _)| name == model) {
            Some((_, total)) => *total = round_to(*total + cost, 2),
            None => self.models.push((model.to_string(), round_to(cost, 2))),
        }
        if is_today {
            self.cost_24h += cost;
        }
    }

    fn into_value(mut self) -> Value {
        self.models.sort_by(|left, right| right.1.total_cmp(&left.1));
        self.models.truncate(5);
        let mut models = Map::new();
        for (name, cost) in self.models {
            models.insert(name, Value::from(cost));
        }
        json!({
            "cost_7d_usd": round_to(self.cost_7d, 2),
            "cost_24h_usd": round_to(self.cost_24h, 2),
            "cache_savings_7d_usd": round_to(self.cache_savings_7d, 2),
            "records_7d": self.records_7d,
            "models_7d": Value::Object(models),
        })
    }
}

fn spend_entry_for<'a>(entries: &'a mut Vec<(String, SpendEntry)>, key: &str) -> &'a mut SpendEntry {
    let position = entries.iter().position(|(name, _)| name == key);
    let index = position.unwrap_or_else(|| {
        entries.push((key.to_string(), SpendEntry::default()));
        entries.len() - 1
    });
    &mut entries[index].1
}

fn spend_map(entries: Vec<(String, SpendEntry)>) -> Value {
    let mut map = Map::new();
    for (key, entry) in entries {
        map.insert(key, entry.into_value());
    }
    Value::Object(map)
}

fn t3_failure(error: String) -> Value {
    json!({"ok": false, "by_provider": {}, "by_pool": {}, "error": error})
}

struct T3CacheEntry {
    modified_ns: u128,
    size: u64,
    timezone_name: String,
    local_date: String,
    result: Value,
}

fn t3_cache() -> &'static Mutex<HashMap<String, T3CacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, T3CacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn resolve_timezone(name: &str) -> TimeZone {
    if name.is_empty() {
        return TimeZone::UTC;
    }
    TimeZone::get(name).unwrap_or(TimeZone::UTC)
}

fn local_today(timezone_name: &str) -> jiff::civil::Date {
    Timestamp::now().to_zoned_datetime(resolve_timezone(timezone_name)).date()
}

fn pool_key_for(provider: &str, model: &str) -> String {
    match provider {
        "antigravity" => {
            let lowered = model.to_lowercase();
            if lowered.contains("claude") || lowered.contains("gpt") {
                "antigravity-3p".to_string()
            } else {
                "antigravity-gemini".to_string()
            }
        }
        "cursor" | "grok" => "cursor-grok".to_string(),
        other => other.to_string(),
    }
}

fn bucket_text(bucket: &Value, key: &str) -> String {
    display_or(bucket.get(key), "")
}

fn summarize_buckets(summary: &Value, today_iso: &str, cutoff_7d: &str) -> (Value, Value) {
    let mut by_provider: Vec<(String, SpendEntry)> = Vec::new();
    let mut by_pool: Vec<(String, SpendEntry)> = Vec::new();
    let no_buckets = Vec::new();
    let buckets = summary
        .get("buckets")
        .and_then(Value::as_array)
        .unwrap_or(&no_buckets);
    for bucket in buckets.iter().filter(|bucket| bucket.is_object()) {
        let day = bucket_text(bucket, "day");
        let provider = bucket_text(bucket, "provider").to_lowercase().trim().to_string();
        if provider.is_empty() || day.as_str() < cutoff_7d {
            continue;
        }
        let cost = finite_float(bucket.get("costUsd")).unwrap_or(0.0).max(0.0);
        let savings = finite_float(bucket.get("cacheSavingsUsd")).unwrap_or(0.0).max(0.0);
        let records = safe_int(bucket.get("records"), 0).max(0);
        let model = display_or(bucket.get("model"), "unknown");
        let is_today = day.as_str() >= today_iso;
        spend_entry_for(&mut by_provider, &provider).add(cost, savings, records, &model, is_today);
        let pool_key = pool_key_for(&provider, &model);
        spend_entry_for(&mut by_pool, &pool_key).add(cost, savings, records, &model, is_today);
    }
    (spend_map(by_provider), spend_map(by_pool))
}

fn modified_nanos(metadata: &std::fs::Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos())
}

fn cached_t3_summary(key: &str, modified_ns: u128, size: u64) -> Option<Value> {
    let cache = t3_cache().lock().unwrap_or_else(PoisonError::into_inner);
    let entry = cache.get(key)?;
    let fresh = entry.modified_ns == modified_ns
        && entry.size == size
        && local_today(&entry.timezone_name).to_string() == entry.local_date;
    fresh.then(|| entry.result.clone())
}

pub fn collect_t3_usage_summary(userdata_dir: &Path) -> Value {
    let cache_path = userdata_dir.join("usage-summary-cache-v1.json");
    if !cache_path.is_file() {
        return t3_failure("usage-summary-cache-v1.json not found".to_string());
    }
    let key = cache_path.to_string_lossy().into_owned();
    let metadata = match std::fs::metadata(&cache_path) {
        Ok(metadata) => metadata,
        Err(error) => return t3_failure(scrub_text(&error.to_string())),
    };
    let modified_ns = modified_nanos(&metadata);
    let size = metadata.len();
    if let Some(cached) = cached_t3_summary(&key, modified_ns, size) {
        return cached;
    }
    let raw: Value = match std::fs::read_to_string(&cache_path)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()))
    {
        Ok(raw) => raw,
        Err(error) => return t3_failure(scrub_text(&error)),
    };
    let entries = raw.get("entries").and_then(Value::as_array).filter(|entries| !entries.is_empty());
    let Some(entries) = entries else {
        return t3_failure("empty summary entries".to_string());
    };
    let Some(summary) = entries[0].get("summary").filter(|summary| summary.is_object()) else {
        return t3_failure("missing summary object".to_string());
    };
    let timezone_name = display_or(summary.get("timeZone"), "").trim().to_string();
    let today = local_today(&timezone_name);
    let cutoff_7d = today
        .checked_sub(Span::new().days(6))
        .map_or_else(|_| today.to_string(), |date| date.to_string());
    let today_iso = today.to_string();
    let (by_provider, by_pool) = summarize_buckets(summary, &today_iso, &cutoff_7d);
    let result = json!({
        "ok": true,
        "read_at": summary.get("readAt").cloned().unwrap_or(Value::Null),
        "by_provider": by_provider,
        "by_pool": by_pool,
    });
    t3_cache().lock().unwrap_or_else(PoisonError::into_inner).insert(
        key,
        T3CacheEntry {
            modified_ns,
            size,
            timezone_name,
            local_date: today_iso,
            result: result.clone(),
        },
    );
    result
}

fn read_fornax_token() -> String {
    if let Ok(token) = std::env::var("FORNAX_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            return token.to_string();
        }
    }
    read_keychain_secret("fornax-token")
}

pub fn read_keychain_secret(service: &str) -> String {
    if !cfg!(target_os = "macos") || which("security").is_none() {
        return String::new();
    }
    let argv = vec![
        "security".to_string(),
        "find-generic-password".to_string(),
        "-s".to_string(),
        service.to_string(),
        "-w".to_string(),
    ];
    match run_command(&argv, Duration::from_secs(3)) {
        CommandResult::Finished { code: 0, stdout, .. } => stdout.trim().to_string(),
        _ => String::new(),
    }
}

pub fn collect_fornax_companion(config: &Config) -> Option<Value> {
    if config.fornax_url.is_empty() {
        return None;
    }
    let url = format!("{}/api/overview", config.fornax_url.trim_end_matches('/'));
    let token = read_fornax_token();
    let authorization = format!("Bearer {token}");
    let mut headers = vec![("Accept", "application/json")];
    if !token.is_empty() {
        headers.push(("Authorization", authorization.as_str()));
    }
    let response = httpclient::get(&url, &headers, Duration::from_secs(3)).ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let data: Value = serde_json::from_str(&response.body).ok()?;
    if !data.is_object() {
        return None;
    }
    let usage = data.get("usage").filter(|value| value.is_object()).unwrap_or(&Value::Null);
    Some(json!({
        "ok": true,
        "balance_cu": optional_number(finite_float(usage.get("balance_cu"))),
        "active_sessions": safe_int(data.get("active_sessions_count"), 0),
        "active_jobs": safe_int(data.get("active_jobs_count"), 0),
        "usage_rate_cu_per_hour": optional_number(finite_float(usage.get("usage_rate_cu_per_hour"))),
    }))
}

fn attach_spend(pool: &mut Value, t3_summary: &Value) {
    if pool.get("spend").is_some() {
        return;
    }
    let pool_id = pool["pool_id"].as_str().unwrap_or("").to_string();
    let provider = pool["provider"].as_str().unwrap_or("").to_string();
    let by_pool = t3_summary.get("by_pool").unwrap_or(&Value::Null);
    let by_provider = t3_summary.get("by_provider").unwrap_or(&Value::Null);
    let source = by_pool.get(&pool_id).or_else(|| {
        if provider == "antigravity" {
            None
        } else {
            by_provider.get(&provider)
        }
    });
    let field = |key: &str, default: Value| {
        source
            .and_then(|spend| spend.get(key))
            .cloned()
            .unwrap_or(default)
    };
    pool["spend"] = json!({
        "cost_7d_usd": field("cost_7d_usd", Value::from(0.0)),
        "cost_24h_usd": field("cost_24h_usd", Value::from(0.0)),
        "cache_savings_7d_usd": field("cache_savings_7d_usd", Value::from(0.0)),
        "records_7d": field("records_7d", Value::from(0)),
    });
}

fn apply_anchor(pool: &mut Value, anchor: Option<&Value>, now: f64) {
    let Some(anchor) = anchor else {
        return;
    };
    let anchor_reset = finite_float(anchor.get("resets_at"));
    let anchor_used = finite_float(anchor.get("used_pct"));
    let missing = pool.get("used_pct").is_none_or(Value::is_null);
    if let (true, Some(reset), Some(used)) = (missing, anchor_reset, anchor_used) {
        if reset > now {
            pool["used_pct"] = Value::from(used);
            pool["resets_at"] = Value::from(reset);
            pool["source"] = Value::from("anchored");
            pool["confidence"] = Value::from("anchored_manual");
        }
    }
}

fn pool_ids_where(pools: &[Value], field: &str, accepted: &[&str]) -> Vec<Value> {
    pools
        .iter()
        .filter(|pool| {
            pool["pacing"]
                .get(field)
                .and_then(Value::as_str)
                .is_some_and(|value| accepted.contains(&value))
        })
        .map(|pool| pool["pool_id"].clone())
        .collect()
}

pub fn collect_overview(config: &Config, store: &Store, probe_claude: bool) -> Result<Value> {
    let now = now_ts();
    let t3_summary = collect_t3_usage_summary(&config.t3_userdata_dir);
    let anchors = store.list_anchors()?;

    let mut raw_pools = vec![collect_claude(config, probe_claude)];
    raw_pools.extend(collect_antigravity(config, Some(now)));
    raw_pools.push(collect_cursor_grok(&t3_summary, anchors.get("cursor-grok"), Some(now)));
    raw_pools.push(collect_opencode(config));

    let mut pools = Vec::with_capacity(raw_pools.len());
    for mut pool in raw_pools {
        attach_spend(&mut pool, &t3_summary);
        let pool_id = pool["pool_id"].as_str().unwrap_or("").to_string();
        apply_anchor(&mut pool, anchors.get(&pool_id), now);
        let burn_rate = store.observed_burn_rate_pct_per_hour(&pool_id, 24.0)?;
        let five_hour_burn = store.five_hour_burn_pct_per_hour(&pool_id, FIVE_HOUR_BURN_WINDOW_MINUTES)?;
        let pacing = evaluate_pool_pacing(&PacingInput {
            used_pct: finite_float(pool.get("used_pct")),
            resets_at: finite_float(pool.get("resets_at")),
            five_hour_used_pct: finite_float(pool.get("five_hour_used_pct")),
            five_hour_resets_at: finite_float(pool.get("five_hour_resets_at")),
            observed_pct_per_hour: burn_rate,
            five_hour_burn_pct_per_hour: five_hour_burn,
            target_remaining_pct: config.target_remaining_pct,
            now_ts: Some(now),
            weekly_reset_elapsed: truthy_optional(pool.get("weekly_reset_elapsed")),
        });
        pool["pacing"] = pacing;
        pools.push(pool);
    }

    apply_cross_provider_offload(&mut pools);
    let surge_pools = pool_ids_where(&pools, "mode", &["SURGE", "ACCELERATE"]);
    let cooldown_pools = pool_ids_where(&pools, "mode", &["COOLDOWN"]);
    let burn_pools = pool_ids_where(&pools, "operating_mode", &["BURN"]);
    let standard_pools = pool_ids_where(&pools, "operating_mode", &["STANDARD"]);
    let economy_pools = pool_ids_where(&pools, "operating_mode", &["ECONOMY"]);
    let global_operating_mode = if !cooldown_pools.is_empty() {
        "ECONOMY"
    } else if !burn_pools.is_empty() {
        "BURN"
    } else if !standard_pools.is_empty() {
        "STANDARD"
    } else {
        "ECONOMY"
    };
    let tracked_pct_pools = pools
        .iter()
        .filter(|pool| !pool["pacing"]["used_pct"].is_null())
        .count();
    let overview = json!({
        "version": VERSION,
        "ts": now,
        "target_remaining_pct": config.target_remaining_pct,
        "summary": {
            "total_pools": pools.len(),
            "tracked_pct_pools": tracked_pct_pools,
            "global_operating_mode": global_operating_mode,
            "operating_modes": {
                "BURN": burn_pools,
                "STANDARD": standard_pools,
                "ECONOMY": economy_pools,
            },
            "swarm_split": compute_swarm_split(&pools),
            "surge_pools": surge_pools,
            "cooldown_pools": cooldown_pools,
            "t3_summary_read_at": t3_summary.get("read_at").cloned().unwrap_or(Value::Null),
        },
        "pools": pools,
        "colab": collect_fornax_companion(config).unwrap_or(Value::Null),
    });
    store.record_snapshot(&overview)?;
    Ok(overview)
}
