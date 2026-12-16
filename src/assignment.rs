use std::collections::hash_map::RandomState;
use std::collections::HashSet;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};

use crate::collectors::{CLAUDE_MODELS, GEMINI_MODELS, THIRD_PARTY_MODELS};
use crate::error::Result;
use crate::pacing::{
    compute_swarm_split, compute_swarm_split_for, recommend_route_restricted, resolve_route_importance,
    resolve_route_profile, RoleProfile, RouteRequest,
};
use crate::store::{RouteDecisionRecord, Store};
use crate::util::{finite_float, now_ts, round_to};

pub const STALE_AFTER_SECONDS: f64 = 600.0;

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
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "claude" => Some(Self::Claude),
            "gemini" => Some(Self::Gemini),
            "grok" => Some(Self::Grok),
            "gpt" => Some(Self::Gpt),
            _ => None,
        }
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
}

#[derive(Debug, PartialEq, Eq)]
pub struct PoolRegistration {
    pub pool_id: &'static str,
    pub driver_kind: &'static str,
    pub provider_instance_id: &'static str,
    pub family: ModelFamily,
    pub models: &'static [&'static str],
    pub default_model: &'static str,
    pub effort: Option<EffortOption>,
}

pub const POOL_REGISTRY: [PoolRegistration; 4] = [
    PoolRegistration {
        pool_id: "claude",
        driver_kind: "claudeAgent",
        provider_instance_id: "claudeAgent",
        family: ModelFamily::Claude,
        models: &CLAUDE_MODELS,
        default_model: "claude-sonnet-5-5",
        effort: Some(EffortOption { name: "effort", default_value: "high" }),
    },
    PoolRegistration {
        pool_id: "antigravity-gemini",
        driver_kind: "antigravity",
        provider_instance_id: "antigravity",
        family: ModelFamily::Gemini,
        models: &GEMINI_MODELS,
        default_model: "gemini-4-neon",
        effort: None,
    },
    PoolRegistration {
        pool_id: "antigravity-3p",
        driver_kind: "antigravity",
        provider_instance_id: "antigravity",
        family: ModelFamily::Claude,
        models: &THIRD_PARTY_MODELS,
        default_model: "claude-sonnet-5-5",
        effort: None,
    },
    PoolRegistration {
        pool_id: "cursor-grok",
        driver_kind: "cursor",
        provider_instance_id: "cursor",
        family: ModelFamily::Grok,
        models: &["grok-4.7"],
        default_model: "grok-4.7",
        effort: Some(EffortOption { name: "reasoning", default_value: "high" }),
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
}

impl Target {
    pub fn to_value(self) -> Value {
        let mut options = Map::new();
        if let Some(effort) = &self.registration.effort {
            options.insert(effort.name.to_string(), Value::from(effort.default_value));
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
}

impl DispatchReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::BestFit => "best_fit",
            Self::Offloaded => "offloaded",
            Self::LowerFitPool => "lower_fit_pool",
            Self::ModelSubstituted => "model_substituted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    QualityHold,
    AllPoolsBlocked,
}

impl WaitReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::QualityHold => "quality_hold",
            Self::AllPoolsBlocked => "all_pools_blocked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    NoPoolCarriesRoleModel,
    IndependentReviewExcludesAll,
    AvailableModelsExcludeAll,
    NoCandidatePool,
    NoDispatchablePool,
}

impl UnavailableReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::NoPoolCarriesRoleModel => "no_pool_carries_role_model",
            Self::IndependentReviewExcludesAll => "independent_review_excludes_all",
            Self::AvailableModelsExcludeAll => "available_models_exclude_all",
            Self::NoCandidatePool => "no_candidate_pool",
            Self::NoDispatchablePool => "no_dispatchable_pool",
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
    let carries_primary = primary.is_some_and(|model| registration.models.contains(&model));
    let primary_family = primary.and_then(ModelFamily::of_model);
    profile
        .recommended_models
        .iter()
        .enumerate()
        .filter(|(index, model)| {
            let same_family_substitute = *index > 0 && ModelFamily::of_model(model) == primary_family;
            registration.models.contains(model) && (!same_family_substitute || carries_primary)
        })
        .map(|(_, model)| *model)
        .collect()
}

struct RoleFit {
    registration: &'static PoolRegistration,
    carried: Vec<&'static str>,
}

fn resolve_eligibility(profile: &RoleProfile, filters: &AssignmentFilters) -> Eligibility {
    let require_independent = filters
        .require_independent_review
        .unwrap_or(profile.role == "review");
    let excluded_family = filters
        .author_family
        .filter(|_| require_independent)
        .and_then(ModelFamily::parse);
    let available: Option<HashSet<&str>> = filters
        .available_models
        .map(|models| models.iter().map(|model| model.trim()).collect());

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
    let independent: Vec<RoleFit> = role_fit
        .into_iter()
        .filter(|fit| Some(fit.registration.family) != excluded_family)
        .collect();
    if independent.is_empty() {
        return Eligibility { pools: Vec::new(), shortfall: UnavailableReason::IndependentReviewExcludesAll };
    }
    let pools: Vec<EligiblePool> = independent
        .into_iter()
        .filter_map(|fit| {
            let mut dispatchable = fit.carried.clone();
            if !dispatchable.contains(&fit.registration.default_model) {
                dispatchable.push(fit.registration.default_model);
            }
            let model = dispatchable
                .iter()
                .copied()
                .find(|model| available.as_ref().is_none_or(|set| set.contains(model)))?;
            Some(EligiblePool {
                target: Target { registration: fit.registration, model },
                substituted: fit.carried.first() != Some(&model),
            })
        })
        .collect();
    Eligibility { pools, shortfall: UnavailableReason::AvailableModelsExcludeAll }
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
        return Decision::Wait {
            seconds: candidate_wait_seconds(primary),
            reason: WaitReason::QualityHold,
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
            None => Decision::Unavailable { reason: UnavailableReason::NoDispatchablePool },
        };
    }
    let Some(chosen) = eligibility.find(candidate_pool_id(primary)) else {
        return Decision::Unavailable { reason: UnavailableReason::NoCandidatePool };
    };
    let quality_priority = candidate_flag(route, "quality_priority");
    let fallback = candidates
        .iter()
        .skip(1)
        .filter(|candidate| {
            candidate_flag(candidate, "can_dispatch")
                && candidate_pool_id(candidate) != candidate_pool_id(primary)
                && (!quality_priority || candidate.get("model_fit").and_then(Value::as_str) == Some("best_fit"))
        })
        .find_map(|candidate| eligibility.find(candidate_pool_id(candidate)))
        .map(|pool| pool.target);
    let offloaded = route.get("offloaded_from").is_some_and(|value| !value.is_null());
    let lower_fit = primary.get("model_fit").and_then(Value::as_str) == Some("fallback");
    let reason = if chosen.substituted {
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

fn normalized_author_family(filters: &AssignmentFilters) -> Option<String> {
    filters
        .author_family
        .map(|family| family.trim().to_lowercase())
        .filter(|family| !family.is_empty())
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
    let no_pools = Vec::new();
    let pools = overview.get("pools").and_then(Value::as_array).unwrap_or(&no_pools);
    let profile = resolve_route_profile(request);
    let importance = resolve_route_importance(request);
    let eligibility = resolve_eligibility(profile, filters);
    let eligible_ids = eligibility.pool_ids();

    let mut route = recommend_route_restricted(pools, request, Some(&eligible_ids));
    let decision = decide(&route, &eligibility);
    let (snapshot_age_sec, stale) = snapshot_status(overview, now);
    let assignment = Assignment {
        route_id: new_route_id(now),
        skill: decision.target().map(|_| profile.pstack_skill),
        decision,
        snapshot_age_sec,
        stale,
    };

    let author_family = normalized_author_family(filters);
    let target = assignment.decision.target();
    store.record_route_decision(&RouteDecisionRecord {
        route_id: &assignment.route_id,
        ts: now,
        role: profile.role,
        task_kind: profile.task_kind,
        importance,
        decision: assignment.decision.code(),
        pool_id: target.map(|target| target.registration.pool_id),
        model: target.map(|target| target.model),
        author_family: author_family.as_deref(),
        reason: assignment.decision.reason_code(),
    })?;

    if let Some(object) = route.as_object_mut() {
        object.insert("swarm_split".to_string(), compute_swarm_split_for(pools, Some(&eligible_ids)));
        object.insert("swarm_split_global".to_string(), compute_swarm_split(pools));
        object.insert("assignment".to_string(), assignment.to_value());
    }
    Ok(route)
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
        recommended_models: &["claude-sonnet-5-5"],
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
        let eligibility = resolve_eligibility(&CLAUDE_ONLY_PROFILE, &filters);
        assert!(eligibility.pools.is_empty());
        assert_eq!(eligibility.shortfall, UnavailableReason::IndependentReviewExcludesAll);
    }

    #[test]
    fn role_without_any_pool_carrying_its_model_reports_its_own_reason() {
        let eligibility = resolve_eligibility(&THIRD_PARTY_ONLY_FABLE_PROFILE, &AssignmentFilters::default());
        assert!(eligibility.pools.is_empty());
        assert_eq!(eligibility.shortfall, UnavailableReason::NoPoolCarriesRoleModel);
    }

    #[test]
    fn every_role_has_an_eligible_pool_without_filters() {
        for profile in &ROLE_PROFILES {
            let eligibility = resolve_eligibility(profile, &AssignmentFilters::default());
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
        }
    }
}
