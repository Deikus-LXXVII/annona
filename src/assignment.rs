use std::collections::hash_map::RandomState;
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use crate::collectors::{CLAUDE_MODELS, GEMINI_MODELS, THIRD_PARTY_MODELS};
use crate::error::{Error, Result};
use crate::outcomes::{self, PoolTarget, RoutingOutcomes};
use crate::pacing::{
    compute_swarm_split, compute_swarm_split_for, recommend_route_promoting, recommend_route_restricted,
    recommend_route_with_blocked_pools, resolve_route_importance, resolve_route_profile, role_profile,
    RoleProfile, RouteRequest,
};
use crate::store::{RouteDecisionRecord, Store};
use crate::util::{finite_float, now_ts, round_to};

pub const STALE_AFTER_SECONDS: f64 = 600.0;
pub const UNKNOWN_RESET_WAIT_SECONDS: i64 = 300;

const ROUTE_ID_PREFIX: &str = "rt_";
const CROCKFORD_LOWERCASE: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
const TIMESTAMP_CHARACTERS: usize = 10;
const RANDOM_CHARACTERS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFamily {
    Claude,
    Gemini,
    Grok,
    Gpt,
}

impl ModelFamily {
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Grok => "grok",
            Self::Gpt => "gpt",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let normalized = name.trim().to_lowercase();
        let by_alias = match normalized.as_str() {
            "claude" | "anthropic" => Some(Self::Claude),
            "gemini" | "google" => Some(Self::Gemini),
            "grok" | "xai" => Some(Self::Grok),
            "gpt" | "openai" | "codex" => Some(Self::Gpt),
            _ => None,
        };
        by_alias
            .or_else(|| Self::of_model(&normalized))
            .or_else(|| Self::of_registry_identifier(&normalized))
    }

    fn of_registry_identifier(identifier: &str) -> Option<Self> {
        let mut families = POOL_REGISTRY
            .iter()
            .filter(|registration| {
                registration.pool_id == identifier
                    || registration.driver_kind.to_lowercase() == identifier
                    || registration.provider_instance_id.to_lowercase() == identifier
            })
            .map(|registration| registration.family);
        let first = families.next()?;
        families.all(|family| family == first).then_some(first)
    }

    pub fn of_model(model: &str) -> Option<Self> {
        [
            ("claude-", Self::Claude),
            ("gemini-", Self::Gemini),
            ("grok-", Self::Grok),
            ("gpt-", Self::Gpt),
        ]
        .into_iter()
        .find_map(|(prefix, family)| model.starts_with(prefix).then_some(family))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct EffortOption {
    pub name: &'static str,
    pub default_value: &'static str,
    pub model_overrides: &'static [(&'static str, &'static str)],
    pub critical_overrides: &'static [(&'static str, &'static str)],
}

impl EffortOption {
    pub fn value_for(&self, model: &str, importance: &str) -> &'static str {
        let critical_overrides = if importance == "critical" { self.critical_overrides } else { &[] };
        critical_overrides
            .iter()
            .chain(self.model_overrides)
            .find_map(|(candidate, value)| (*candidate == model).then_some(*value))
            .unwrap_or(self.default_value)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PoolRegistration {
    pub pool_id: &'static str,
    pub driver_kind: &'static str,
    pub provider_instance_id: &'static str,
    pub family: ModelFamily,
    pub models: &'static [&'static str],
    pub model_equivalents: &'static [(&'static str, &'static str)],
    pub default_model: &'static str,
    pub effort: Option<EffortOption>,
}

impl PoolRegistration {
    pub fn model_serving(&self, recommended: &str) -> Option<&'static str> {
        self.models.iter().copied().find(|model| *model == recommended).or_else(|| {
            self.model_equivalents
                .iter()
                .find_map(|(requested, served)| (*requested == recommended).then_some(*served))
        })
    }
}

pub const POOL_REGISTRY: [PoolRegistration; 4] = [
    PoolRegistration {
        pool_id: "claude",
        driver_kind: "claudeAgent",
        provider_instance_id: "claudeAgent",
        family: ModelFamily::Claude,
        models: &CLAUDE_MODELS,
        model_equivalents: &[],
        default_model: "claude-sonnet-5-6",
        effort: Some(EffortOption {
            name: "effort",
            default_value: "high",
            model_overrides: &[("claude-opus-5-6", "medium")],
            critical_overrides: &[("claude-opus-5-6", "high")],
        }),
    },
    PoolRegistration {
        pool_id: "antigravity-gemini",
        driver_kind: "antigravity",
        provider_instance_id: "antigravity",
        family: ModelFamily::Gemini,
        models: &GEMINI_MODELS,
        model_equivalents: &[],
        default_model: "gemini-4-neon",
        effort: Some(EffortOption {
            name: "thought_level",
            default_value: "high",
            model_overrides: &[("gemini-helium", "xhigh")],
            critical_overrides: &[],
        }),
    },
    PoolRegistration {
        pool_id: "antigravity-3p",
        driver_kind: "antigravity",
        provider_instance_id: "antigravity",
        family: ModelFamily::Claude,
        models: &THIRD_PARTY_MODELS,
        model_equivalents: &[
            ("claude-opus-5-6", "claude-opus-5-5"),
            ("claude-sonnet-5-6", "claude-sonnet-5-5"),
        ],
        default_model: "claude-sonnet-5-5",
        effort: Some(EffortOption {
            name: "thought_level",
            default_value: "high",
            model_overrides: &[],
            critical_overrides: &[],
        }),
    },
    PoolRegistration {
        pool_id: "cursor-grok",
        driver_kind: "cursor",
        provider_instance_id: "cursor",
        family: ModelFamily::Grok,
        models: &["grok-4.7"],
        model_equivalents: &[],
        default_model: "grok-4.7",
        effort: Some(EffortOption {
            name: "reasoning",
            default_value: "high",
            model_overrides: &[],
            critical_overrides: &[],
        }),
    },
];

pub fn pool_registration(pool_id: &str) -> Option<&'static PoolRegistration> {
    POOL_REGISTRY.iter().find(|registration| registration.pool_id == pool_id)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AssignmentFilters<'a> {
    pub author_family: Option<&'a str>,
    pub available_models: Option<&'a [String]>,
    pub require_independent_review: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub registration: &'static PoolRegistration,
    pub model: &'static str,
    pub effort_value: Option<&'static str>,
}

impl Target {
    fn new(registration: &'static PoolRegistration, model: &'static str, importance: &str) -> Self {
        let effort_value = registration.effort.as_ref().map(|effort| effort.value_for(model, importance));
        Self { registration, model, effort_value }
    }

    pub fn to_value(self) -> Value {
        let mut options = Map::new();
        if let (Some(effort), Some(value)) = (&self.registration.effort, self.effort_value) {
            options.insert(effort.name.to_string(), Value::from(value));
        }
        json!({
            "pool_id": self.registration.pool_id,
            "driver_kind": self.registration.driver_kind,
            "provider_instance_id": self.registration.provider_instance_id,
            "model": self.model,
            "options": options,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchReason {
    BestFit,
    Offloaded,
    LowerFitPool,
    ModelSubstituted,
    OutcomeTiebreak,
}

impl DispatchReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::BestFit => "best_fit",
            Self::Offloaded => "offloaded",
            Self::LowerFitPool => "lower_fit_pool",
            Self::ModelSubstituted => "model_substituted",
            Self::OutcomeTiebreak => "outcome_tiebreak",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    QualityHold,
    AllPoolsBlocked,
    ResetUnknown,
}

impl WaitReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::QualityHold => "quality_hold",
            Self::AllPoolsBlocked => "all_pools_blocked",
            Self::ResetUnknown => "reset_unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    NoPoolCarriesRoleModel,
    IndependentReviewExcludesAll,
    AvailableModelsExcludeAll,
    NoCandidatePool,
    PrimaryModelUnavailable,
}

impl UnavailableReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::NoPoolCarriesRoleModel => "no_pool_carries_role_model",
            Self::IndependentReviewExcludesAll => "independent_review_excludes_all",
            Self::AvailableModelsExcludeAll => "available_models_exclude_all",
            Self::NoCandidatePool => "no_candidate_pool",
            Self::PrimaryModelUnavailable => "primary_model_unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Dispatch {
        target: Target,
        fallback: Option<Target>,
        reason: DispatchReason,
    },
    Wait {
        seconds: i64,
        reason: WaitReason,
    },
    Unavailable {
        reason: UnavailableReason,
    },
}

impl Decision {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Dispatch { .. } => "dispatch",
            Self::Wait { .. } => "wait",
            Self::Unavailable { .. } => "unavailable",
        }
    }

    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::Dispatch { reason, .. } => reason.code(),
            Self::Wait { reason, .. } => reason.code(),
            Self::Unavailable { reason } => reason.code(),
        }
    }

    pub fn target(&self) -> Option<Target> {
        match self {
            Self::Dispatch { target, .. } => Some(*target),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Assignment {
    pub route_id: String,
    pub decision: Decision,
    pub skill: Option<&'static str>,
    pub snapshot_age_sec: f64,
    pub stale: bool,
}

impl Assignment {
    pub fn to_value(&self) -> Value {
        let (target, fallback, wait_seconds) = match &self.decision {
            Decision::Dispatch { target, fallback, .. } => (
                target.to_value(),
                fallback.map_or(Value::Null, Target::to_value),
                Value::Null,
            ),
            Decision::Wait { seconds, .. } => (Value::Null, Value::Null, Value::from(*seconds)),
            Decision::Unavailable { .. } => (Value::Null, Value::Null, Value::Null),
        };
        json!({
            "route_id": self.route_id,
            "decision": self.decision.code(),
            "target": target,
            "skill": self.skill,
            "fallback": fallback,
            "reason": self.decision.reason_code(),
            "wait_seconds": wait_seconds,
            "snapshot_age_sec": self.snapshot_age_sec,
            "stale": self.stale,
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct EligiblePool {
    target: Target,
    substituted: bool,
}

struct Eligibility {
    pools: Vec<EligiblePool>,
    shortfall: UnavailableReason,
}

impl Eligibility {
    fn pool_ids(&self) -> HashSet<String> {
        self.pools
            .iter()
            .map(|pool| pool.target.registration.pool_id.to_string())
            .collect()
    }

    fn find(&self, pool_id: &str) -> Option<&EligiblePool> {
        self.pools
            .iter()
            .find(|pool| pool.target.registration.pool_id == pool_id)
    }
}

fn models_carried_for_role(profile: &RoleProfile, registration: &PoolRegistration) -> Vec<&'static str> {
    let primary = profile.recommended_models.first().copied();
    let carries_primary = primary.and_then(|model| registration.model_serving(model)).is_some();
    let primary_family = primary.and_then(ModelFamily::of_model);
    profile
        .recommended_models
        .iter()
        .enumerate()
        .filter(|(index, model)| {
            let same_family_substitute = *index > 0 && ModelFamily::of_model(model) == primary_family;
            !same_family_substitute || carries_primary
        })
        .filter_map(|(_, model)| registration.model_serving(model))
        .collect()
}

struct RoleFit {
    registration: &'static PoolRegistration,
    carried: Vec<&'static str>,
}

fn requires_independent_review(profile: &RoleProfile, filters: &AssignmentFilters) -> bool {
    filters
        .require_independent_review
        .unwrap_or(profile.task_kind == "review")
}

fn is_quality_importance(importance: &str) -> bool {
    matches!(importance, "high" | "critical")
}

fn registered_models() -> Vec<&'static str> {
    let mut models: Vec<&'static str> = Vec::new();
    for registration in &POOL_REGISTRY {
        for model in registration.models {
            if !models.contains(model) {
                models.push(model);
            }
        }
    }
    models
}

pub fn allowed_models(profile: &RoleProfile, importance: &str, filters: &AssignmentFilters) -> Vec<&'static str> {
    if !is_quality_importance(importance) {
        return registered_models();
    }
    let mut models = profile.recommended_models.to_vec();
    if profile.task_kind == "review" && requires_independent_review(profile, filters) {
        for model in role_profile("review").map_or(&[][..], |review| review.recommended_models) {
            if !models.contains(model) {
                models.push(model);
            }
        }
    }
    for registration in &POOL_REGISTRY {
        for (requested, served) in registration.model_equivalents {
            if models.contains(requested) && !models.contains(served) {
                models.push(served);
            }
        }
    }
    models
}

fn models_dispatchable_in_pool(fit: &RoleFit, allowed: &[&'static str]) -> Vec<&'static str> {
    let registration = fit.registration;
    let mut models: Vec<&'static str> = Vec::new();
    for model in fit
        .carried
        .iter()
        .copied()
        .chain(std::iter::once(registration.default_model))
        .chain(registration.models.iter().copied())
    {
        if allowed.contains(&model) && !models.contains(&model) {
            models.push(model);
        }
    }
    models
}

fn resolve_eligibility(profile: &RoleProfile, importance: &str, filters: &AssignmentFilters) -> Eligibility {
    let excluded_family = filters
        .author_family
        .filter(|_| requires_independent_review(profile, filters))
        .and_then(ModelFamily::parse);
    let available: Option<HashSet<&str>> = filters
        .available_models
        .map(|models| models.iter().map(|model| model.trim()).collect());
    let quality_priority = is_quality_importance(importance);
    let allowed = allowed_models(profile, importance, filters);

    let primary_family = profile
        .recommended_models
        .first()
        .and_then(|model| ModelFamily::of_model(model));
    let role_fit: Vec<RoleFit> = profile
        .all_pools
        .iter()
        .filter_map(|pool_id| pool_registration(pool_id))
        .map(|registration| RoleFit {
            registration,
            carried: models_carried_for_role(profile, registration),
        })
        .filter(|fit| !fit.carried.is_empty() || Some(fit.registration.family) != primary_family)
        .collect();
    if role_fit.is_empty() {
        return Eligibility { pools: Vec::new(), shortfall: UnavailableReason::NoPoolCarriesRoleModel };
    }
    let every_fit: Vec<&RoleFit> = role_fit.iter().collect();
    let independent: Vec<&RoleFit> = every_fit
        .iter()
        .copied()
        .filter(|fit| Some(fit.registration.family) != excluded_family)
        .collect();
    if independent.is_empty() {
        return Eligibility { pools: Vec::new(), shortfall: UnavailableReason::IndependentReviewExcludesAll };
    }
    let dispatchable_pools = |fits: &[&RoleFit]| -> Vec<EligiblePool> {
        fits.iter()
            .filter_map(|fit| {
                let model = models_dispatchable_in_pool(fit, &allowed)
                    .into_iter()
                    .find(|model| available.as_ref().is_none_or(|set| set.contains(model)))?;
                Some(EligiblePool {
                    target: Target::new(fit.registration, model, importance),
                    substituted: !quality_priority && !fit.carried.contains(&model),
                })
            })
            .collect()
    };
    let pools = dispatchable_pools(&independent);
    let exclusion_caused_shortfall = pools.is_empty()
        && excluded_family.is_some()
        && quality_priority
        && profile.task_kind != "review"
        && !dispatchable_pools(&every_fit).is_empty();
    let shortfall = if exclusion_caused_shortfall {
        UnavailableReason::IndependentReviewExcludesAll
    } else if quality_priority {
        UnavailableReason::PrimaryModelUnavailable
    } else {
        UnavailableReason::AvailableModelsExcludeAll
    };
    Eligibility { pools, shortfall }
}

fn candidate_flag(candidate: &Value, key: &str) -> bool {
    candidate.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn candidate_pool_id(candidate: &Value) -> &str {
    candidate.get("pool_id").and_then(Value::as_str).unwrap_or("")
}

fn candidate_wait_seconds(candidate: &Value) -> i64 {
    candidate.get("wait_seconds").and_then(Value::as_i64).unwrap_or(0).max(0)
}

fn decide(route: &Value, eligibility: &Eligibility) -> Decision {
    if eligibility.pools.is_empty() {
        return Decision::Unavailable { reason: eligibility.shortfall };
    }
    let no_candidates = Vec::new();
    let candidates = route
        .get("candidates")
        .and_then(Value::as_array)
        .unwrap_or(&no_candidates);
    let Some(primary) = candidates.first() else {
        return Decision::Unavailable { reason: UnavailableReason::NoCandidatePool };
    };
    if candidate_flag(route, "quality_hold") {
        return match candidate_wait_seconds(primary) {
            0 => Decision::Wait { seconds: UNKNOWN_RESET_WAIT_SECONDS, reason: WaitReason::ResetUnknown },
            seconds => Decision::Wait { seconds, reason: WaitReason::QualityHold },
        };
    }
    if !candidate_flag(primary, "can_dispatch") {
        let shortest_wait = candidates
            .iter()
            .map(candidate_wait_seconds)
            .filter(|seconds| *seconds > 0)
            .min();
        return match shortest_wait {
            Some(seconds) => Decision::Wait { seconds, reason: WaitReason::AllPoolsBlocked },
            None => Decision::Wait { seconds: UNKNOWN_RESET_WAIT_SECONDS, reason: WaitReason::ResetUnknown },
        };
    }
    let Some(chosen) = eligibility.find(candidate_pool_id(primary)) else {
        return Decision::Unavailable { reason: UnavailableReason::NoCandidatePool };
    };
    let quality_priority = candidate_flag(route, "quality_priority");
    let primary_fit = primary.get("model_fit").and_then(Value::as_str);
    let fallback = candidates
        .iter()
        .skip(1)
        .filter(|candidate| {
            candidate_flag(candidate, "can_dispatch")
                && candidate_pool_id(candidate) != candidate_pool_id(primary)
                && (!quality_priority || candidate.get("model_fit").and_then(Value::as_str) == primary_fit)
        })
        .find_map(|candidate| eligibility.find(candidate_pool_id(candidate)))
        .map(|pool| pool.target);
    let offloaded = route.get("offloaded_from").is_some_and(|value| !value.is_null());
    let lower_fit = primary.get("model_fit").and_then(Value::as_str) == Some("fallback");
    let outcome_tiebreak = route.get("outcome_tiebreak").is_some_and(|detail| !detail.is_null());
    let reason = if outcome_tiebreak {
        DispatchReason::OutcomeTiebreak
    } else if chosen.substituted {
        DispatchReason::ModelSubstituted
    } else if offloaded {
        DispatchReason::Offloaded
    } else if lower_fit {
        DispatchReason::LowerFitPool
    } else {
        DispatchReason::BestFit
    };
    Decision::Dispatch { target: chosen.target, fallback, reason }
}

fn snapshot_status(overview: &Value, now: f64) -> (f64, bool) {
    let Some(snapshot_ts) = finite_float(overview.get("ts")).filter(|ts| *ts > 0.0) else {
        return (0.0, true);
    };
    let age = (now - snapshot_ts).max(0.0);
    let no_pools = Vec::new();
    let pools = overview.get("pools").and_then(Value::as_array).unwrap_or(&no_pools);
    let reset_passed = pools.iter().any(|pool| {
        ["resets_at", "five_hour_resets_at"].iter().any(|key| {
            finite_float(pool.get(*key)).is_some_and(|reset| reset > snapshot_ts && reset <= now)
        })
    });
    (round_to(age, 1), age > STALE_AFTER_SECONDS || reset_passed)
}

fn encode_base32(value: u128, characters: usize) -> String {
    (0..characters)
        .rev()
        .map(|position| CROCKFORD_LOWERCASE[((value >> (5 * position)) & 31) as usize] as char)
        .collect()
}

pub fn new_route_id(now: f64) -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let milliseconds = (now.max(0.0) * 1000.0) as u128;
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(sequence);
    hasher.write_u128(milliseconds);
    let high = hasher.finish();
    hasher.write_u64(high);
    let low = hasher.finish();
    let randomness = (u128::from(high) << 64) | u128::from(low);
    format!(
        "{ROUTE_ID_PREFIX}{}{}",
        encode_base32(milliseconds, TIMESTAMP_CHARACTERS),
        encode_base32(randomness, RANDOM_CHARACTERS)
    )
}

pub(crate) fn declared_author_family(filters: &AssignmentFilters) -> Result<Option<ModelFamily>> {
    let Some(given) = filters.author_family.map(str::trim).filter(|given| !given.is_empty()) else {
        return Ok(None);
    };
    ModelFamily::parse(given).map(Some).ok_or_else(|| {
        Error::value(format!(
            "unsupported author_family: {given}; use claude, gemini, grok or gpt, a vendor name (anthropic, google, xai, openai, codex), a model id, or an unambiguous driver kind or provider id"
        ))
    })
}

pub struct EvaluatedRoute {
    pub route: Value,
    pub assignment: Assignment,
    pub role: &'static str,
    pub task_kind: &'static str,
    pub importance: &'static str,
    pub author_family: Option<&'static str>,
}

impl EvaluatedRoute {
    pub fn decision_record(&self, ts: f64) -> RouteDecisionRecord<'_> {
        let target = self.assignment.decision.target();
        RouteDecisionRecord {
            route_id: &self.assignment.route_id,
            ts,
            role: self.role,
            task_kind: self.task_kind,
            importance: self.importance,
            decision: self.assignment.decision.code(),
            pool_id: target.map(|target| target.registration.pool_id),
            model: target.map(|target| target.model),
            author_family: self.author_family,
            reason: self.assignment.decision.reason_code(),
        }
    }
}

pub fn evaluate_route(
    overview: &Value,
    request: &RouteRequest,
    filters: &AssignmentFilters,
    observed: Option<&RoutingOutcomes>,
    now: f64,
) -> Result<EvaluatedRoute> {
    let author_family = declared_author_family(filters)?;
    let no_pools = Vec::new();
    let pools = overview.get("pools").and_then(Value::as_array).unwrap_or(&no_pools);
    let profile = resolve_route_profile(request);
    let importance = resolve_route_importance(request);
    let eligibility = resolve_eligibility(profile, importance, filters);
    let eligible_ids = eligibility.pool_ids();

    let mut route = recommend_route_restricted(pools, request, Some(&eligible_ids));
    let mut decision_route = recommend_route_with_blocked_pools(pools, request, Some(&eligible_ids));
    if let Some(stats) = observed {
        let pool_targets: Vec<PoolTarget> = eligibility
            .pools
            .iter()
            .map(|pool| PoolTarget {
                pool_id: pool.target.registration.pool_id,
                provider: pool.target.registration.driver_kind,
                model: pool.target.model,
                substituted: pool.substituted,
            })
            .collect();
        if let Some(tiebreak) = outcomes::find_outcome_tiebreak(&route, profile.role, &pool_targets, stats) {
            route = recommend_route_promoting(pools, request, Some(&eligible_ids), false, &tiebreak.to_pool);
            decision_route = recommend_route_promoting(pools, request, Some(&eligible_ids), true, &tiebreak.to_pool);
            outcomes::attach_outcome_tiebreak(&mut route, &tiebreak);
            outcomes::attach_outcome_tiebreak(&mut decision_route, &tiebreak);
        }
        outcomes::annotate_observed_outcomes(&mut route, profile.role, &pool_targets, stats);
    }
    let decision = decide(&decision_route, &eligibility);
    let (snapshot_age_sec, stale) = snapshot_status(overview, now);
    let assignment = Assignment {
        route_id: new_route_id(now),
        skill: decision.target().map(|_| profile.pstack_skill),
        decision,
        snapshot_age_sec,
        stale,
    };

    if let Some(object) = route.as_object_mut() {
        object.insert("swarm_split".to_string(), compute_swarm_split_for(pools, Some(&eligible_ids)));
        object.insert("swarm_split_global".to_string(), compute_swarm_split(pools));
        object.insert("assignment".to_string(), assignment.to_value());
    }
    Ok(EvaluatedRoute {
        route,
        assignment,
        role: profile.role,
        task_kind: profile.task_kind,
        importance,
        author_family: author_family.map(ModelFamily::name),
    })
}

pub fn route_with_assignment(
    store: &Store,
    overview: &Value,
    request: &RouteRequest,
    filters: &AssignmentFilters,
) -> Result<Value> {
    route_with_assignment_at(store, overview, request, filters, now_ts())
}

pub fn route_with_assignment_at(
    store: &Store,
    overview: &Value,
    request: &RouteRequest,
    filters: &AssignmentFilters,
    now: f64,
) -> Result<Value> {
    let observed = outcomes::load_cached(store, now);
    let evaluated = evaluate_route(overview, request, filters, observed.as_ref(), now)?;
    store.expire_stale_reservations(now)?;
    store.record_route_decision(&evaluated.decision_record(now))?;
    Ok(evaluated.route)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pacing::ROLE_PROFILES;

    const CLAUDE_ONLY_PROFILE: RoleProfile = RoleProfile {
        role: "synthetic",
        task_kind: "code",
        pstack_tier: "worker",
        pstack_model: "sonnet",
        recommended_models: &["claude-sonnet-5-6"],
        best_fit_pools: &["claude", "antigravity-3p"],
        all_pools: &["claude", "antigravity-3p"],
        default_importance: "normal",
        pstack_skill: "poteto-mode",
    };

    const THIRD_PARTY_ONLY_FABLE_PROFILE: RoleProfile = RoleProfile {
        role: "synthetic",
        task_kind: "code",
        pstack_tier: "worker",
        pstack_model: "fable",
        recommended_models: &["claude-fable-5-2"],
        best_fit_pools: &["antigravity-3p"],
        all_pools: &["antigravity-3p"],
        default_importance: "normal",
        pstack_skill: "poteto-mode",
    };

    #[test]
    fn independence_that_removes_every_role_pool_reports_its_own_reason() {
        let filters = AssignmentFilters {
            author_family: Some("claude"),
            require_independent_review: Some(true),
            ..AssignmentFilters::default()
        };
        let eligibility = resolve_eligibility(&CLAUDE_ONLY_PROFILE, "normal", &filters);
        assert!(eligibility.pools.is_empty());
        assert_eq!(eligibility.shortfall, UnavailableReason::IndependentReviewExcludesAll);
    }

    #[test]
    fn role_without_any_pool_carrying_its_model_reports_its_own_reason() {
        let eligibility = resolve_eligibility(&THIRD_PARTY_ONLY_FABLE_PROFILE, "normal", &AssignmentFilters::default());
        assert!(eligibility.pools.is_empty());
        assert_eq!(eligibility.shortfall, UnavailableReason::NoPoolCarriesRoleModel);
    }

    #[test]
    fn every_role_has_an_eligible_pool_without_filters() {
        for profile in &ROLE_PROFILES {
            let eligibility = resolve_eligibility(profile, "normal", &AssignmentFilters::default());
            assert!(!eligibility.pools.is_empty(), "{}", profile.role);
        }
    }

    #[test]
    fn registry_models_belong_to_their_pool_family() {
        for registration in &POOL_REGISTRY {
            for model in registration.models {
                assert_eq!(ModelFamily::of_model(model), Some(registration.family), "{model}");
            }
            assert!(registration.models.contains(&registration.default_model));
            for (requested, served) in registration.model_equivalents {
                assert!(!registration.models.contains(requested), "{requested} is served directly by {}", registration.pool_id);
                assert!(registration.models.contains(served), "{served} missing from {}", registration.pool_id);
            }
            if let Some(effort) = &registration.effort {
                for (model, value) in effort.model_overrides.iter().chain(effort.critical_overrides) {
                    assert!(registration.models.contains(model), "override {model} missing from {}", registration.pool_id);
                    assert!(!value.is_empty(), "empty effort override for {model}");
                }
            }
        }
    }
}
