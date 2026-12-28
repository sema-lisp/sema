//! Model pricing lookup.
//!
//! Pricing comes from a single source of truth: a snapshot of [models.dev](https://models.dev)
//! (MIT-licensed data) vendored at `pricing-data.json` and embedded at build time via
//! `include_str!`. Refresh it with `jake update-pricing` (see
//! `scripts/update-pricing.sh`) and ship the diff in a patch release — we deliberately do
//! not fetch pricing at runtime (no dependency on a third-party endpoint we don't control;
//! see `docs/plans/archive/2026-06-18-llm-pricing-models-dev.md`).
//!
//! Resolution order in [`model_pricing`]:
//! 1. Custom per-pattern overrides set via `(llm/set-pricing ...)`.
//! 2. The embedded models.dev snapshot.
//!
//! All prices are USD per 1,000,000 tokens.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

use crate::types::Usage;

/// Vendored pricing snapshot, generated from models.dev by `jake update-pricing`.
const EMBEDDED_PRICING_JSON: &str = include_str!("pricing-data.json");

#[derive(Debug, serde::Deserialize)]
struct PricingData {
    updated_at: String,
    prices: Vec<PricingEntry>,
}

fn default_true() -> bool {
    true
}

/// Token window limits for a model, sourced from models.dev.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModelLimits {
    /// Total context window (tokens).
    pub context_window: Option<u32>,
    /// Explicit input token cap when separate from `context_window` (for example GPT-5.5).
    pub input_limit: Option<u32>,
    /// Maximum output tokens per response.
    pub output_limit: Option<u32>,
}

impl ModelLimits {
    /// Effective input token limit: the smaller of `input_limit` and `context_window`
    /// when both are known, otherwise whichever is present.
    pub fn input_window(&self) -> Option<u32> {
        match (self.input_limit, self.context_window) {
            (Some(i), Some(c)) => Some(i.min(c)),
            (Some(i), None) => Some(i),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        }
    }
}

/// Pricing and window limits for one model entry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelInfo {
    pub input_cost: f64,
    pub output_cost: f64,
    pub cache_read_cost: Option<f64>,
    pub cache_write_cost: Option<f64>,
    pub limits: ModelLimits,
}

#[derive(Debug, serde::Deserialize)]
struct PricingEntry {
    id: String,
    vendor: String,
    #[allow(dead_code)]
    #[serde(default)]
    name: String,
    input: f64,
    output: f64,
    #[serde(default)]
    input_cached: Option<f64>,
    #[serde(default)]
    cache_write: Option<f64>,
    #[serde(default)]
    context_window: Option<u32>,
    #[serde(default)]
    input_limit: Option<u32>,
    #[serde(default)]
    output_limit: Option<u32>,
    /// True for the canonical first-party listing of this id (the lab over resellers).
    /// Bare-id lookups use canonical entries; every vendor listing is still kept for
    /// provider-qualified lookups.
    #[serde(default = "default_true")]
    canonical: bool,
}

impl PricingEntry {
    fn to_info(&self) -> ModelInfo {
        ModelInfo {
            input_cost: self.input,
            output_cost: self.output,
            cache_read_cost: self.input_cached,
            cache_write_cost: self.cache_write,
            limits: ModelLimits {
                context_window: self.context_window,
                input_limit: self.input_limit,
                output_limit: self.output_limit,
            },
        }
    }
}

/// Parsed, indexed form of the embedded snapshot.
struct EmbeddedPricing {
    updated_at: String,
    /// Bare `id` → model info, canonical (first-party) listing only.
    by_id: HashMap<String, ModelInfo>,
    /// `"vendor/id"` → model info, for every vendor listing (resellers/gateways included).
    by_qualified: HashMap<String, ModelInfo>,
    /// `(id, info)` for longest-substring fallback matching (canonical only).
    entries: Vec<(String, ModelInfo)>,
}

static EMBEDDED: OnceLock<EmbeddedPricing> = OnceLock::new();

fn embedded() -> &'static EmbeddedPricing {
    EMBEDDED.get_or_init(|| {
        // Invariant: pricing-data.json is vendored, compiled in, and validated by
        // `test_embedded_pricing_parses` — a parse failure here means a broken build.
        let data: PricingData = serde_json::from_str(EMBEDDED_PRICING_JSON)
            .expect("embedded pricing-data.json must be valid JSON (run `jake update-pricing`)");
        let mut by_id = HashMap::new();
        let mut by_qualified = HashMap::with_capacity(data.prices.len());
        let mut entries = Vec::new();
        for e in &data.prices {
            let info = e.to_info();
            by_qualified.insert(format!("{}/{}", e.vendor, e.id), info);
            if e.canonical {
                by_id.insert(e.id.clone(), info);
                entries.push((e.id.clone(), info));
            }
        }
        EmbeddedPricing {
            updated_at: data.updated_at,
            by_id,
            by_qualified,
            entries,
        }
    })
}

thread_local! {
    static CUSTOM_PRICING: RefCell<HashMap<String, (f64, f64)>> = RefCell::new(HashMap::new());
}

fn lookup_custom(model: &str) -> Option<(f64, f64)> {
    CUSTOM_PRICING.with(|p| {
        p.borrow()
            .iter()
            .find(|(pattern, _)| model.contains(pattern.as_str()))
            .map(|(_, pricing)| *pricing)
    })
}

fn lookup_embedded_info(model: &str) -> Option<ModelInfo> {
    let p = embedded();
    // Exact match on canonical bare id, then on an explicit "vendor/id".
    if let Some(info) = p.by_id.get(model).or_else(|| p.by_qualified.get(model)) {
        return Some(*info);
    }
    // Substring fallback: longest matching id wins (handles dated/suffixed variants).
    p.entries
        .iter()
        .filter(|(id, _)| model.contains(id.as_str()))
        .max_by_key(|(id, _)| id.len())
        .map(|(_, info)| *info)
}

fn lookup_embedded_info_for(provider: &str, model: &str) -> Option<ModelInfo> {
    let qualified = format!("{}/{}", vendor_for_provider(provider), model);
    if let Some(info) = embedded().by_qualified.get(&qualified) {
        return Some(*info);
    }
    lookup_embedded_info(model)
}

/// Map a Sema provider name to its models.dev vendor key.
///
/// Known renames are aliased; any other provider name passes through unchanged, so a
/// provider added later whose name already matches a models.dev vendor (e.g. `azure`,
/// `openrouter`, `together`) gets correct per-vendor pricing with no code change here.
fn vendor_for_provider(provider: &str) -> &str {
    match provider {
        "gemini" => "google",
        "moonshot" => "moonshotai",
        other => other,
    }
}

/// Returns pricing and token limits for `model` using the canonical first-party entry.
/// Custom pricing set via `(llm/set-pricing ...)` overrides the input/output costs while
/// preserving any embedded limits.
pub fn model_info(model: &str) -> Option<ModelInfo> {
    let embedded_info = lookup_embedded_info(model);
    if let Some((input_cost, output_cost)) = lookup_custom(model) {
        return Some(match embedded_info {
            Some(mut info) => {
                info.input_cost = input_cost;
                info.output_cost = output_cost;
                info.cache_read_cost = None;
                info.cache_write_cost = None;
                info
            }
            None => ModelInfo {
                input_cost,
                output_cost,
                cache_read_cost: None,
                cache_write_cost: None,
                limits: ModelLimits::default(),
            },
        });
    }
    embedded_info
}

/// Provider-aware variant of [`model_info`].
pub fn model_info_for(provider: &str, model: &str) -> Option<ModelInfo> {
    let embedded_info = lookup_embedded_info_for(provider, model);
    if let Some((input_cost, output_cost)) = lookup_custom(model) {
        return Some(match embedded_info {
            Some(mut info) => {
                info.input_cost = input_cost;
                info.output_cost = output_cost;
                info.cache_read_cost = None;
                info.cache_write_cost = None;
                info
            }
            None => ModelInfo {
                input_cost,
                output_cost,
                cache_read_cost: None,
                cache_write_cost: None,
                limits: ModelLimits::default(),
            },
        });
    }
    embedded_info
}

/// Returns token window limits for `model` from the canonical first-party entry.
pub fn model_limits(model: &str) -> Option<ModelLimits> {
    lookup_embedded_info(model).map(|info| info.limits)
}

/// Provider-aware token window limits for `model` as served by `provider`.
pub fn model_limits_for(provider: &str, model: &str) -> Option<ModelLimits> {
    lookup_embedded_info_for(provider, model).map(|info| info.limits)
}

/// Returns `(input_cost_per_million, output_cost_per_million)` for a model, using the
/// canonical first-party price.
pub fn model_pricing(model: &str) -> Option<(f64, f64)> {
    lookup_custom(model)
        .or_else(|| lookup_embedded_info(model).map(|i| (i.input_cost, i.output_cost)))
}

/// Provider-aware pricing: resolves the price for `model` as served by `provider`, so
/// resellers/gateways that list the same model id at a different price get their own rate.
/// Falls back to the canonical price when the provider doesn't list the model.
pub fn model_pricing_for(provider: &str, model: &str) -> Option<(f64, f64)> {
    if let Some(price) = lookup_custom(model) {
        return Some(price);
    }
    lookup_embedded_info_for(provider, model).map(|i| (i.input_cost, i.output_cost))
}

/// Compute `(prompt_cost, completion_cost)` in USD, pricing prompt-cache read and
/// write tokens according to provider accounting semantics:
/// - Additive (Anthropic): `prompt_tokens` excludes cache read/write tokens.
/// - Inclusive (OpenAI, Gemini, xAI, Mistral, Moonshot, Groq, gateways):
///   `cache_read_input_tokens` (and any `cache_creation_input_tokens`) are a subset
///   of `prompt_tokens`.
fn cost_split_from(info: ModelInfo, provider: &str, usage: &Usage) -> (f64, f64) {
    let prompt_cost =
        if usage.cache_read_input_tokens == 0 && usage.cache_creation_input_tokens == 0 {
            usage.prompt_tokens as f64 * info.input_cost / 1_000_000.0
        } else {
            let cache_read_rate = info.cache_read_cost.unwrap_or(info.input_cost * 0.10);
            let cache_write_rate = info.cache_write_cost.unwrap_or(info.input_cost * 1.25);
            let uncached_prompt_tokens =
                if crate::context::is_additive_cache_provider(provider, &usage.model) {
                    usage.prompt_tokens
                } else {
                    usage.prompt_tokens.saturating_sub(
                        usage
                            .cache_read_input_tokens
                            .saturating_add(usage.cache_creation_input_tokens),
                    )
                };
            (uncached_prompt_tokens as f64 * info.input_cost
                + usage.cache_read_input_tokens as f64 * cache_read_rate
                + usage.cache_creation_input_tokens as f64 * cache_write_rate)
                / 1_000_000.0
        };
    let completion_cost = usage.completion_tokens as f64 * info.output_cost / 1_000_000.0;
    (prompt_cost, completion_cost)
}

/// Calculate cost in USD from usage, using the canonical first-party price.
pub fn calculate_cost(usage: &Usage) -> Option<f64> {
    model_info(&usage.model).map(|info| {
        let (prompt, completion) = cost_split_from(info, "", usage);
        prompt + completion
    })
}

/// Provider-aware cost: like [`calculate_cost`] but prices the model as served by `provider`.
pub fn calculate_cost_for(provider: &str, usage: &Usage) -> Option<f64> {
    calculate_cost_split_for(provider, usage).map(|(prompt, completion)| prompt + completion)
}

/// Provider-aware cost split: `(prompt_cost, completion_cost)` in USD. Used to surface the
/// per-direction breakdown some backends (OpenInference `llm.cost.prompt`/`.completion`)
/// expect, alongside the combined total from [`calculate_cost_for`].
pub fn calculate_cost_split_for(provider: &str, usage: &Usage) -> Option<(f64, f64)> {
    model_info_for(provider, &usage.model).map(|info| cost_split_from(info, provider, usage))
}

/// Set custom pricing for a model pattern (substring match), overriding the embedded snapshot.
pub fn set_custom_pricing(model_pattern: &str, input_per_million: f64, output_per_million: f64) {
    CUSTOM_PRICING.with(|p| {
        p.borrow_mut().insert(
            model_pattern.to_string(),
            (input_per_million, output_per_million),
        );
    });
}

/// Clear all custom pricing overrides. Called when resetting interpreter runtime state.
pub fn clear_custom_pricing() {
    CUSTOM_PRICING.with(|p| p.borrow_mut().clear());
}

/// Snapshot (clone) the current thread's custom-pricing overrides. Custom pricing is
/// TASK-SNAPSHOT config: the LLM dynamic scope parks this map onto a suspended task so a
/// sibling's `(llm/set-pricing ...)` cannot reprice work already in flight (see
/// `builtins::LlmDynScope`). The map is small (per-call overrides), so a clone is cheap.
pub(crate) fn snapshot_custom_pricing() -> HashMap<String, (f64, f64)> {
    CUSTOM_PRICING.with(|p| p.borrow().clone())
}

/// Overwrite the current thread's custom-pricing overrides with `map`. The dynamic-scope
/// swap uses this to reinstall a task's own pricing snapshot when it is scheduled back in.
pub(crate) fn restore_custom_pricing(map: HashMap<String, (f64, f64)>) {
    CUSTOM_PRICING.with(|p| *p.borrow_mut() = map);
}

/// True when no custom-pricing overrides are active on this thread (fast-path predicate
/// for the LLM dynamic-scope empty check — no clone).
pub(crate) fn custom_pricing_is_empty() -> bool {
    CUSTOM_PRICING.with(|p| p.borrow().is_empty())
}

/// Returns the pricing source name and the snapshot's `updated_at` date.
pub fn pricing_status() -> (&'static str, Option<String>) {
    ("embedded", Some(embedded().updated_at.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_embedded_pricing_parses() {
        let p = embedded();
        assert!(
            p.entries.len() > 500,
            "expected a substantial snapshot, got {}",
            p.entries.len()
        );
        assert!(!p.updated_at.is_empty());
    }

    #[test]
    fn test_current_default_models_are_priced() {
        // Every provider's current default (see providers.md) must resolve to a price,
        // so llm/cost and budgets work out of the box.
        for model in [
            "claude-sonnet-4-6",
            "gpt-5.5",
            "gemini-3.5-flash",
            "grok-4.3",
            "mistral-large-latest",
            "kimi-k2.6",
            "llama-3.3-70b-versatile",
        ] {
            assert!(
                model_pricing(model).is_some(),
                "no embedded price for default model {model}"
            );
        }
    }

    #[test]
    fn test_known_prices_match_official() {
        // Spot-check canonical first-party prices (USD per 1M tokens).
        assert_eq!(model_pricing("gpt-5.5"), Some((5.0, 30.0)));
        assert_eq!(model_pricing("claude-sonnet-4-6"), Some((3.0, 15.0)));
        assert_eq!(model_pricing("grok-4.3"), Some((1.25, 2.5)));
        assert_eq!(model_pricing("mistral-large-latest"), Some((0.7, 2.1)));
    }

    #[test]
    fn test_qualified_vendor_id_lookup() {
        // "vendor/id" form resolves to the same price as the bare id.
        assert_eq!(
            model_pricing("anthropic/claude-sonnet-4-6"),
            model_pricing("claude-sonnet-4-6"),
        );
    }

    #[test]
    fn test_provider_aware_lookup_canonical() {
        // Provider-qualified lookup resolves to the first-party price.
        assert_eq!(model_pricing_for("openai", "gpt-5.5"), Some((5.0, 30.0)));
        assert_eq!(
            model_pricing_for("anthropic", "claude-sonnet-4-6"),
            Some((3.0, 15.0))
        );
    }

    #[test]
    fn test_provider_alias_mapping() {
        // Sema provider names that differ from models.dev vendor keys are aliased.
        assert_eq!(vendor_for_provider("gemini"), "google");
        assert_eq!(vendor_for_provider("moonshot"), "moonshotai");
        assert_eq!(vendor_for_provider("openai"), "openai");
        assert_eq!(
            model_pricing_for("gemini", "gemini-3.5-flash"),
            Some((1.5, 7.5))
        );
        assert_eq!(
            model_pricing_for("moonshot", "kimi-k2.6"),
            Some((0.95, 4.0))
        );
    }

    #[test]
    fn test_provider_unknown_falls_back_to_canonical() {
        // An unknown provider that doesn't list the model falls back to the canonical price.
        assert_eq!(
            model_pricing_for("some-future-provider", "gpt-5.5"),
            Some((5.0, 30.0))
        );
    }

    #[test]
    fn test_calculate_cost_for_provider() {
        let usage = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 0,
            model: "gpt-5.5".to_string(),
            ..Default::default()
        };
        assert_eq!(calculate_cost_for("openai", &usage), Some(5.0));
    }

    #[test]
    fn test_substring_match_for_dated_variant() {
        // A dated/suffixed model id falls back to the longest matching base id.
        let dated = model_pricing("claude-sonnet-4-6-20260217");
        assert_eq!(dated, model_pricing("claude-sonnet-4-6"));
    }

    #[test]
    fn test_custom_pricing_wins_over_embedded() {
        set_custom_pricing("gpt-5.5", 1.0, 2.0);
        assert_eq!(model_pricing("gpt-5.5"), Some((1.0, 2.0)));
        clear_custom_pricing();
        // Back to embedded after clearing.
        assert_eq!(model_pricing("gpt-5.5"), Some((5.0, 30.0)));
    }

    #[test]
    fn test_unknown_model_returns_none() {
        clear_custom_pricing();
        assert!(model_pricing("totally-unknown-model-xyz-999").is_none());
    }

    #[test]
    fn test_calculate_cost() {
        let usage = Usage {
            prompt_tokens: 1_000_000,
            completion_tokens: 1_000_000,
            model: "gpt-5.5".to_string(),
            ..Default::default()
        };
        // 1M input @ $5 + 1M output @ $30 = $35.
        let cost = calculate_cost(&usage).unwrap();
        assert!((cost - 35.0).abs() < 1e-9, "got {cost}");
    }

    #[test]
    fn test_pricing_status_reports_embedded() {
        let (source, updated_at) = pricing_status();
        assert_eq!(source, "embedded");
        assert!(updated_at.is_some());
    }

    #[test]
    fn test_model_limits_populated_from_snapshot() {
        let sonnet = model_limits_for("anthropic", "claude-sonnet-4-6").expect("sonnet limits");
        assert!(sonnet.context_window.unwrap_or(0) >= 200_000);
        assert!(sonnet.output_limit.unwrap_or(0) >= 64_000);
        assert_eq!(sonnet.input_window(), sonnet.context_window);

        let gpt55 = model_limits_for("openai", "gpt-5.5").expect("gpt-5.5 limits");
        assert_eq!(gpt55.context_window, Some(1_050_000));
        assert_eq!(gpt55.input_limit, Some(922_000));
        assert_eq!(gpt55.output_limit, Some(128_000));
        // When both input_limit and context_window are present, input_window picks the smaller.
        assert_eq!(gpt55.input_window(), Some(922_000));

        let info = model_info_for("anthropic", "claude-sonnet-4-6").expect("sonnet info");
        assert_eq!(info.cache_read_cost, Some(0.3));
        assert_eq!(info.cache_write_cost, Some(3.75));
    }

    #[test]
    fn test_model_limits_input_window_fallbacks() {
        let only_ctx = ModelLimits {
            context_window: Some(200_000),
            input_limit: None,
            output_limit: Some(64_000),
        };
        assert_eq!(only_ctx.input_window(), Some(200_000));

        let only_input = ModelLimits {
            context_window: None,
            input_limit: Some(128_000),
            output_limit: None,
        };
        assert_eq!(only_input.input_window(), Some(128_000));

        assert_eq!(ModelLimits::default().input_window(), None);
    }

    #[test]
    fn test_cache_aware_cost_anthropic_additive() {
        // claude-sonnet-4-6: input=$3.0, output=$15.0, cache_read=$0.3, cache_write=$3.75
        let usage = Usage {
            prompt_tokens: 1_000,
            completion_tokens: 500,
            model: "claude-sonnet-4-6".to_string(),
            cache_read_input_tokens: 100_000,
            cache_creation_input_tokens: 20_000,
        };
        // prompt_cost = (1_000*3.0 + 100_000*0.3 + 20_000*3.75) / 1e6 = 0.108
        // completion_cost = (500*15.0) / 1e6 = 0.0075
        let (prompt, completion) = calculate_cost_split_for("anthropic", &usage).unwrap();
        assert!((prompt - 0.108).abs() < 1e-12, "prompt={prompt}");
        assert!(
            (completion - 0.0075).abs() < 1e-12,
            "completion={completion}"
        );
        let total = calculate_cost_for("anthropic", &usage).unwrap();
        assert!((total - 0.1155).abs() < 1e-12, "total={total}");
        // Canonical (provider == "") infers Anthropic additive semantics from "claude-*" prefix.
        let canonical = calculate_cost(&usage).unwrap();
        assert!((canonical - 0.1155).abs() < 1e-12, "canonical={canonical}");
    }

    #[test]
    fn test_cache_aware_cost_openai_inclusive() {
        let info = model_info_for("openai", "gpt-5.5").expect("gpt-5.5 info");
        let cache_read_rate = info.cache_read_cost.unwrap_or(info.input_cost * 0.10);
        let usage = Usage {
            prompt_tokens: 100_000,
            completion_tokens: 1_000,
            model: "gpt-5.5".to_string(),
            cache_read_input_tokens: 80_000,
            cache_creation_input_tokens: 0,
        };
        let expected_prompt = (20_000.0 * info.input_cost + 80_000.0 * cache_read_rate) / 1e6;
        let expected_completion = 1_000.0 * info.output_cost / 1e6;
        let (prompt, completion) = calculate_cost_split_for("openai", &usage).unwrap();
        assert!(
            (prompt - expected_prompt).abs() < 1e-12,
            "prompt={prompt}, expected={expected_prompt}"
        );
        assert!(
            (completion - expected_completion).abs() < 1e-12,
            "completion={completion}, expected={expected_completion}"
        );
        // Must be strictly cheaper than uncached 100K tokens.
        assert!(prompt < 100_000.0 * info.input_cost / 1e6);
    }
}
