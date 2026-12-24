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
pub const THIRD_PARTY_MODELS: [&str; 2] = ["claude-opus-5-5", "claude-sonnet-5-5"];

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

#[cfg(test)]
mod tests {
    use super::*;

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
