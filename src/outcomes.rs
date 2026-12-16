use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use crate::collectors::read_keychain_secret;
use crate::config::Config;
use crate::httpclient;
use crate::store::Store;
use crate::util::{now_ts, round_to};

pub const MIN_OBSERVED_SAMPLES: i64 = 10;
pub const MIN_ACCEPTANCE_MARGIN: f64 = 0.05;
pub const CACHE_REFRESH_SECONDS: f64 = 6.0 * 3600.0;
pub const CACHE_MAX_AGE_SECONDS: f64 = 12.0 * 3600.0;
pub const WINDOW_DAYS: i64 = 30;
pub const CACHE_KEY: &str = "tabularium_routing_outcomes";
pub const ATTEMPT_KEY: &str = "tabularium_routing_attempt";
pub const RETRY_BACKOFF_SECONDS: f64 = 900.0;
pub const REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(900);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const TOKEN_KEYCHAIN_SERVICE: &str = "tabularium-token";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutcomeGroup {
    pub role: String,
    pub provider: String,
    pub model: String,
    pub sample_count: i64,
    pub accepted: i64,
    pub rework_required: i64,
    pub rejected: i64,
    pub infrastructure_failure: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ObservedOutcomes {
    pub sample_count: i64,
    pub quality_samples: i64,
    pub acceptance_rate: Option<f64>,
    pub rework_rate: Option<f64>,
    pub rejection_rate: Option<f64>,
    pub infra_failure_rate: Option<f64>,
}

impl ObservedOutcomes {
    pub fn is_reliable(&self) -> bool {
        self.quality_samples >= MIN_OBSERVED_SAMPLES
    }

    pub fn to_value(&self) -> Value {
        json!({
            "n": self.sample_count,
            "quality_samples": self.quality_samples,
            "acceptance_rate": self.acceptance_rate,
            "rework_rate": self.rework_rate,
            "rejection_rate": self.rejection_rate,
            "infra_failure_rate": self.infra_failure_rate,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingOutcomes {
    pub groups: Vec<OutcomeGroup>,
}

fn count_field(group: &Value, key: &str) -> i64 {
    group.get(key).and_then(Value::as_i64).unwrap_or(0).max(0)
}

fn text_field(group: &Value, key: &str) -> String {
    group.get(key).and_then(Value::as_str).unwrap_or("").trim().to_lowercase()
}

impl RoutingOutcomes {
    pub fn from_payload(payload: &Value) -> Option<Self> {
        let groups = payload.get("groups")?.as_array()?;
        let parsed = groups
            .iter()
            .filter(|group| group.is_object())
            .map(|group| OutcomeGroup {
                role: text_field(group, "role"),
                provider: text_field(group, "provider"),
                model: text_field(group, "model"),
                sample_count: count_field(group, "n"),
                accepted: count_field(group, "accepted"),
                rework_required: count_field(group, "rework_required"),
                rejected: count_field(group, "rejected"),
                infrastructure_failure: count_field(group, "infrastructure_failure"),
            })
            .filter(|group| group.sample_count > 0 && !group.role.is_empty() && !group.model.is_empty())
            .collect();
        Some(Self { groups: parsed })
    }

    pub fn to_payload(&self) -> Value {
        let groups: Vec<Value> = self
            .groups
            .iter()
            .map(|group| {
                json!({
                    "role": group.role,
                    "provider": group.provider,
                    "model": group.model,
                    "n": group.sample_count,
                    "accepted": group.accepted,
                    "rework_required": group.rework_required,
                    "rejected": group.rejected,
                    "infrastructure_failure": group.infrastructure_failure,
                })
            })
            .collect();
        json!({"groups": groups})
    }

    pub fn observed(&self, role: &str, provider: &str, model: &str) -> Option<ObservedOutcomes> {
        let (role, provider, model) = (role.to_lowercase(), provider.to_lowercase(), model.to_lowercase());
        let matching: Vec<&OutcomeGroup> = self
            .groups
            .iter()
            .filter(|group| group.role == role && group.provider == provider && group.model == model)
            .collect();
        if matching.is_empty() {
            return None;
        }
        let total = |select: fn(&OutcomeGroup) -> i64| matching.iter().map(|group| select(group)).sum::<i64>();
        let sample_count = total(|group| group.sample_count);
        let accepted = total(|group| group.accepted);
        let rework_required = total(|group| group.rework_required);
        let rejected = total(|group| group.rejected);
        let infrastructure_failures = total(|group| group.infrastructure_failure);
        let quality_samples = accepted + rework_required + rejected;
        let rate = |numerator: i64, denominator: i64| {
            (denominator > 0).then(|| round_to(numerator as f64 / denominator as f64, 3))
        };
        Some(ObservedOutcomes {
            sample_count,
            quality_samples,
            acceptance_rate: rate(accepted, quality_samples),
            rework_rate: rate(rework_required, quality_samples),
            rejection_rate: rate(rejected, quality_samples),
            infra_failure_rate: rate(infrastructure_failures, quality_samples + infrastructure_failures),
        })
    }
}

fn read_token() -> String {
    if let Ok(token) = std::env::var("TABULARIUM_TOKEN") {
        let token = token.trim();
        if !token.is_empty() {
            return token.to_string();
        }
    }
    read_keychain_secret(TOKEN_KEYCHAIN_SERVICE)
}

pub fn fetch_routing_outcomes(config: &Config) -> Option<RoutingOutcomes> {
    let base = config.tabularium_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let url = format!("{base}/analytics/routing?since_days={WINDOW_DAYS}");
    let token = read_token();
    let authorization = format!("Bearer {token}");
    let mut headers = vec![("Accept", "application/json")];
    if !token.is_empty() {
        headers.push(("Authorization", authorization.as_str()));
    }
    let response = httpclient::get(&url, &headers, FETCH_TIMEOUT).ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let payload: Value = serde_json::from_str(&response.body).ok()?;
    RoutingOutcomes::from_payload(&payload)
}

pub fn refresh_if_stale(config: &Config, store: &Store, now: f64) -> bool {
    if config.tabularium_url.trim().is_empty() {
        return false;
    }
    let cached_at = store.load_state(CACHE_KEY).ok().flatten().map(|(timestamp, _)| timestamp);
    if cached_at.is_some_and(|timestamp| now - timestamp < CACHE_REFRESH_SECONDS) {
        return false;
    }
    let last_attempt = store.load_state(ATTEMPT_KEY).ok().flatten().map(|(timestamp, _)| timestamp);
    if last_attempt.is_some_and(|timestamp| now - timestamp < RETRY_BACKOFF_SECONDS) {
        return false;
    }
    let _ = store.save_state(ATTEMPT_KEY, now, &json!({}));
    let Some(fetched) = fetch_routing_outcomes(config) else {
        return false;
    };
    store.save_state(CACHE_KEY, now, &fetched.to_payload()).is_ok()
}

pub fn load_cached(store: &Store, now: f64) -> Option<RoutingOutcomes> {
    let (timestamp, payload) = store.load_state(CACHE_KEY).ok().flatten()?;
    if now - timestamp > CACHE_MAX_AGE_SECONDS {
        return None;
    }
    RoutingOutcomes::from_payload(&payload)
}

pub struct OutcomeRefresher {
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl OutcomeRefresher {
    pub fn start(config: Config, store: Arc<Store>) -> Option<Self> {
        if config.tabularium_url.trim().is_empty() {
            return None;
        }
        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let loop_signal = Arc::clone(&stop_signal);
        let worker = thread::Builder::new()
            .name("annona-outcomes".to_string())
            .spawn(move || {
                let (flag, condvar) = &*loop_signal;
                loop {
                    let _ = catch_unwind(AssertUnwindSafe(|| refresh_if_stale(&config, &store, now_ts())));
                    let guard = flag.lock().unwrap_or_else(PoisonError::into_inner);
                    let (stopped, _) = condvar
                        .wait_timeout_while(guard, REFRESH_CHECK_INTERVAL, |stopped| !*stopped)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *stopped {
                        return;
                    }
                }
            })
            .ok()?;
        Some(Self { stop_signal, worker: Mutex::new(Some(worker)) })
    }

    pub fn stop(&self) {
        let (flag, condvar) = &*self.stop_signal;
        *flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
        condvar.notify_all();
        self.worker.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PoolTarget<'a> {
    pub pool_id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub substituted: bool,
}

fn candidate_text<'a>(candidate: &'a Value, key: &str) -> &'a str {
    candidate.get(key).and_then(Value::as_str).unwrap_or("")
}

fn target_for<'a, 'b>(candidate: &Value, targets: &'b [PoolTarget<'a>]) -> Option<&'b PoolTarget<'a>> {
    let pool_id = candidate_text(candidate, "pool_id");
    targets.iter().find(|target| target.pool_id == pool_id)
}

fn observed_for_candidate(
    candidate: &Value,
    role: &str,
    targets: &[PoolTarget],
    stats: &RoutingOutcomes,
) -> Option<ObservedOutcomes> {
    let target = target_for(candidate, targets)?;
    stats.observed(role, target.provider, target.model)
}

pub fn annotate_observed_outcomes(route: &mut Value, role: &str, targets: &[PoolTarget], stats: &RoutingOutcomes) {
    let Some(candidates) = route.get_mut("candidates").and_then(Value::as_array_mut) else {
        return;
    };
    for candidate in candidates {
        let Some(observed) = observed_for_candidate(candidate, role, targets, stats) else {
            continue;
        };
        if let Some(object) = candidate.as_object_mut() {
            object.insert("observed_outcomes".to_string(), observed.to_value());
        }
    }
    let first = route
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
        .cloned();
    if let (Some(first), Some(object)) = (first, route.as_object_mut()) {
        if object.get("recommended").is_some_and(Value::is_object) {
            object.insert("recommended".to_string(), first);
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutcomeTiebreak {
    pub from_pool: String,
    pub to_pool: String,
    pub from_acceptance_rate: f64,
    pub to_acceptance_rate: f64,
}

impl OutcomeTiebreak {
    pub fn to_value(&self) -> Value {
        json!({
            "from_pool": self.from_pool,
            "to_pool": self.to_pool,
            "from_acceptance_rate": self.from_acceptance_rate,
            "to_acceptance_rate": self.to_acceptance_rate,
        })
    }
}

fn same_tie_group(primary: &Value, candidate: &Value, targets: &[PoolTarget]) -> bool {
    let substituted = |entry: &Value| target_for(entry, targets).is_some_and(|target| target.substituted);
    candidate_text(primary, "model_fit") == candidate_text(candidate, "model_fit")
        && candidate_text(primary, "mode") == candidate_text(candidate, "mode")
        && candidate_text(primary, "operating_mode") == candidate_text(candidate, "operating_mode")
        && primary.get("can_dispatch") == candidate.get("can_dispatch")
        && substituted(primary) == substituted(candidate)
}

fn reliable_acceptance_rate(
    candidate: &Value,
    role: &str,
    targets: &[PoolTarget],
    stats: &RoutingOutcomes,
) -> Option<f64> {
    observed_for_candidate(candidate, role, targets, stats)
        .filter(ObservedOutcomes::is_reliable)
        .and_then(|observed| observed.acceptance_rate)
}

pub fn find_outcome_tiebreak(
    route: &Value,
    role: &str,
    targets: &[PoolTarget],
    stats: &RoutingOutcomes,
) -> Option<OutcomeTiebreak> {
    let quality_first = route.get("quality_priority").and_then(Value::as_bool).unwrap_or(false)
        || route.get("quality_hold").and_then(Value::as_bool).unwrap_or(false);
    if quality_first {
        return None;
    }
    let candidates = route.get("candidates").and_then(Value::as_array)?;
    let primary = candidates.first()?;
    if primary.get("can_dispatch").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let primary_rate = reliable_acceptance_rate(primary, role, targets, stats)?;
    let mut winner: Option<(&Value, f64)> = None;
    for candidate in candidates.iter().skip(1) {
        if !same_tie_group(primary, candidate, targets) {
            continue;
        }
        let Some(rate) = reliable_acceptance_rate(candidate, role, targets, stats) else {
            continue;
        };
        if rate > winner.map_or(primary_rate, |(_, best)| best) {
            winner = Some((candidate, rate));
        }
    }
    let (winner, winner_rate) = winner?;
    (winner_rate - primary_rate + 1e-9 >= MIN_ACCEPTANCE_MARGIN).then(|| OutcomeTiebreak {
        from_pool: candidate_text(primary, "pool_id").to_string(),
        to_pool: candidate_text(winner, "pool_id").to_string(),
        from_acceptance_rate: primary_rate,
        to_acceptance_rate: winner_rate,
    })
}

pub fn attach_outcome_tiebreak(route: &mut Value, tiebreak: &OutcomeTiebreak) {
    if let Some(object) = route.as_object_mut() {
        object.insert("outcome_tiebreak".to_string(), tiebreak.to_value());
    }
}
