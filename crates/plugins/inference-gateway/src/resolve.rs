//! The five-layer intersection (IG §4.1–§4.2; spec 017 decisions 6–9): pure, so it is table-tested.
//!
//! A model is usable for an instance when every layer allows it: the platform layer and the price
//! table (layer 1), the tenant layer (2), the client layer (3), the instance's runtime (4). A lower
//! layer only removes. A class's **effective models** are its primary and fallbacks that survive,
//! in order.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_platform_api::inference::{ClassModels, InferenceClientPolicy, InferenceTenantPolicy};
use rust_decimal::Decimal;
use time::OffsetDateTime;

use crate::config::{ModelProvider, PlatformLayer, PriceEntry, Wire};

/// The task classes a release may name (IA §6, agent repo `[models]`).
pub const CLASSES: [&str; 5] = ["plan", "code", "review", "cheap", "chat"];

/// One price in force.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Price {
    /// USD per million input tokens.
    pub input_per_m: Decimal,
    /// USD per million output tokens.
    pub output_per_m: Decimal,
    /// USD per million cache reads.
    pub cache_read_per_m: Decimal,
    /// USD per million cache writes.
    pub cache_write_per_m: Decimal,
    /// `list` or `negotiated`.
    pub source: String,
    /// `<model>@<valid_from>`.
    pub version: String,
    /// When it applies from.
    pub valid_from: OffsetDateTime,
}

/// The price table, by model, each model's prices by `valid_from`.
#[derive(Debug, Clone, Default)]
pub struct PriceBook {
    by_model: BTreeMap<String, Vec<Price>>,
}

impl PriceBook {
    /// From the configuration.
    #[must_use]
    pub fn new(entries: &[PriceEntry]) -> Self {
        let mut by_model: BTreeMap<String, Vec<Price>> = BTreeMap::new();
        for e in entries {
            let valid_from = e.valid_from.unwrap_or(OffsetDateTime::UNIX_EPOCH);
            let stamp = valid_from
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            by_model.entry(e.model.clone()).or_default().push(Price {
                input_per_m: e.input_per_m,
                output_per_m: e.output_per_m,
                cache_read_per_m: e.cache_read_per_m,
                cache_write_per_m: e.cache_write_per_m,
                source: e.price_source.clone(),
                version: format!("{}@{stamp}", e.model),
                valid_from,
            });
        }
        for prices in by_model.values_mut() {
            prices.sort_by_key(|p| p.valid_from);
        }
        Self { by_model }
    }

    /// The price of `model` in force at `at`.
    #[must_use]
    pub fn at(&self, model: &str, at: OffsetDateTime) -> Option<&Price> {
        self.by_model
            .get(model)?
            .iter()
            .rev()
            .find(|p| p.valid_from <= at)
    }

    /// Every row (for the `prices` table).
    pub fn rows(&self) -> impl Iterator<Item = (&String, &Price)> {
        self.by_model
            .iter()
            .flat_map(|(m, ps)| ps.iter().map(move |p| (m, p)))
    }
}

/// Layer 1 and what it knows of providers and prices.
#[derive(Debug, Clone, Copy)]
pub struct Catalog<'a> {
    /// The configured providers.
    pub providers: &'a BTreeMap<String, ModelProvider>,
    /// The prices.
    pub prices: &'a PriceBook,
    /// The platform layer.
    pub platform: &'a PlatformLayer,
    /// Providers a caller's kill switch has stopped (removed like an exclusion, decision 23).
    pub killed_providers: &'a BTreeSet<String>,
    /// Now (for the price in force).
    pub now: OffsetDateTime,
}

/// The caller-set layers 2 and 3 (absent = no restriction).
#[derive(Debug, Clone, Copy, Default)]
pub struct Layers<'a> {
    /// The tenant layer.
    pub tenant: Option<&'a InferenceTenantPolicy>,
    /// The client layer.
    pub client: Option<&'a InferenceClientPolicy>,
}

/// Layer 4: the instance.
#[derive(Debug, Clone, Copy)]
pub struct Instance<'a> {
    /// Task class → models.
    pub classes: &'a BTreeMap<String, ClassModels>,
    /// The providers the runtime can call (empty = any).
    pub runtime_providers_callable: &'a [String],
}

/// Why a model is not usable (the `reason` of `422 class_unusable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    /// No configured provider for its prefix (or no prefix).
    Provider,
    /// No price in force.
    Unpriced,
    /// A layer excludes it (allow-lists, exclusions, regions, no-training, price cap, a kill).
    Excluded,
    /// The instance's runtime cannot call its provider.
    Runtime,
}

impl Unusable {
    /// The reason code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Unpriced => "unpriced",
            Self::Excluded => "excluded",
            Self::Runtime => "runtime",
        }
    }
}

/// The provider of `provider/model`.
#[must_use]
pub fn provider_of(model: &str) -> Option<&str> {
    model
        .split_once('/')
        .map(|(p, _)| p)
        .filter(|p| !p.is_empty())
}

fn listed(list: Option<&Vec<String>>, value: &str) -> bool {
    list.is_none_or(|l| l.iter().any(|x| x == value))
}

/// Whether `model` passes every layer.
///
/// # Errors
/// The first layer that refuses it.
pub fn usable(
    model: &str,
    catalog: &Catalog<'_>,
    layers: &Layers<'_>,
    instance: &Instance<'_>,
) -> Result<(), Unusable> {
    let provider_id = provider_of(model).ok_or(Unusable::Provider)?;
    let provider = catalog
        .providers
        .get(provider_id)
        .ok_or(Unusable::Provider)?;
    let price = catalog
        .prices
        .at(model, catalog.now)
        .ok_or(Unusable::Unpriced)?;
    // Layer 1.
    if !listed(
        catalog.platform.allowed_model_providers.as_ref(),
        provider_id,
    ) || !listed(catalog.platform.allowed_models.as_ref(), model)
        || catalog.killed_providers.contains(provider_id)
    {
        return Err(Unusable::Excluded);
    }
    // Layer 2.
    if let Some(t) = layers.tenant {
        let excluded = t
            .data_exclusions
            .iter()
            .any(|x| x == provider_id || x == model);
        let too_dear = t
            .max_list_price_usd_per_mtok
            .is_some_and(|cap| price.output_per_m > cap);
        if !listed(t.allowed_model_providers.as_ref(), provider_id)
            || !listed(t.allowed_models.as_ref(), model)
            || excluded
            || too_dear
        {
            return Err(Unusable::Excluded);
        }
    }
    // Layer 3.
    if let Some(c) = layers.client {
        let excluded = c.exclusions.iter().any(|x| x == provider_id || x == model);
        let region_ok = c
            .allowed_regions
            .as_ref()
            .is_none_or(|allowed| provider.regions.iter().any(|r| allowed.contains(r)));
        if !listed(c.allowed_model_providers.as_ref(), provider_id)
            || excluded
            || !region_ok
            || (c.no_training && provider.trains_on_api_data)
        {
            return Err(Unusable::Excluded);
        }
    }
    // Layer 4.
    if !instance.runtime_providers_callable.is_empty()
        && !instance
            .runtime_providers_callable
            .iter()
            .any(|p| p == provider_id)
    {
        return Err(Unusable::Runtime);
    }
    Ok(())
}

/// Each class's effective models, in order (primary, then fallbacks).
#[must_use]
pub fn effective(
    catalog: &Catalog<'_>,
    layers: &Layers<'_>,
    instance: &Instance<'_>,
) -> BTreeMap<String, Vec<String>> {
    instance
        .classes
        .iter()
        .map(|(class, models)| {
            let list = std::iter::once(&models.primary)
                .chain(models.fallbacks.iter())
                .filter(|m| usable(m, catalog, layers, instance).is_ok())
                .cloned()
                .collect::<Vec<_>>();
            (class.clone(), dedup(list))
        })
        .collect()
}

fn dedup(list: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    list.into_iter()
        .filter(|m| seen.insert(m.clone()))
        .collect()
}

/// Registration's check (decision 7): every class keeps at least one model.
///
/// # Errors
/// `(class, reason)` for the first class left empty (`reason` from its primary).
pub fn check_classes(
    catalog: &Catalog<'_>,
    layers: &Layers<'_>,
    instance: &Instance<'_>,
) -> Result<(), (String, Unusable)> {
    for (class, models) in instance.classes {
        let reasons: Vec<Unusable> = std::iter::once(&models.primary)
            .chain(models.fallbacks.iter())
            .map(|m| usable(m, catalog, layers, instance))
            .filter_map(Result::err)
            .collect();
        if reasons.len() == 1 + models.fallbacks.len() {
            return Err((class.clone(), reasons[0]));
        }
    }
    Ok(())
}

/// Whether `allowed` (`provider/model`) is what `asked` names (with or without the prefix).
#[must_use]
pub fn matches(allowed: &str, asked: &str) -> bool {
    allowed == asked || allowed.split_once('/').is_some_and(|(_, m)| m == asked)
}

/// The models to try for one request, in order (decisions 8, 9), and the model the runtime asked
/// for when it was substituted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The first is the model answered; the rest are fallbacks (at most 2).
    pub chain: Vec<String>,
    /// `X-Ever-Routed-From`: the asked model, when it was not allowed and was replaced.
    pub substituted_from: Option<String>,
}

/// Picks the chain for `asked` on `wire`. `cheap_only`: past the budget under `downgrade_class`.
#[must_use]
pub fn route(
    asked: &str,
    class: &str,
    effective: &BTreeMap<String, Vec<String>>,
    providers: &BTreeMap<String, ModelProvider>,
    wire: Wire,
    cheap_only: bool,
) -> Option<Route> {
    let on_wire = |m: &&String| {
        provider_of(m)
            .and_then(|p| providers.get(p))
            .is_some_and(|p| p.wire == wire)
    };
    let empty = Vec::new();
    let cheap = effective.get("cheap").unwrap_or(&empty);
    let own = if cheap_only {
        cheap
    } else {
        effective.get(class).unwrap_or(&empty)
    };
    let chain_from = |list: &Vec<String>, first: &String| -> Vec<String> {
        std::iter::once(first.clone())
            .chain(list.iter().filter(|m| *m != first).filter(on_wire).cloned())
            .take(3)
            .collect()
    };
    // The asked model, if this class (or `cheap`) allows it on this wire.
    for list in [own, cheap] {
        if let Some(found) = list.iter().filter(on_wire).find(|m| matches(m, asked)) {
            return Some(Route {
                chain: chain_from(list, found),
                substituted_from: None,
            });
        }
    }
    // Substitution: the class's first model on this wire.
    let first = own.iter().find(on_wire)?;
    Some(Route {
        chain: chain_from(own, first),
        substituted_from: Some(asked.to_owned()),
    })
}

/// Every effective model of every class (`GET /v1/models`).
#[must_use]
pub fn all_models(effective: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut all: Vec<String> = effective.values().flatten().cloned().collect();
    all.sort();
    all.dedup();
    all
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use ever_one_platform_api::inference::{
        ClassModels, InferenceClientPolicy, InferenceTenantPolicy,
    };
    use rust_decimal::Decimal;
    use serde_json::json;
    use time::OffsetDateTime;

    use super::{
        Catalog, Instance, Layers, PriceBook, Unusable, check_classes, effective, route, usable,
    };
    use crate::config::{ModelProvider, PlatformLayer, PriceEntry, Wire};

    fn providers() -> BTreeMap<String, ModelProvider> {
        serde_json::from_value(json!({
            "anthropic": { "wire": "anthropic", "base_url": "https://a", "regions": ["us", "eu"] },
            "openai": { "wire": "openai", "base_url": "https://o", "regions": ["us"] },
            "trainer": { "wire": "openai", "base_url": "https://t", "regions": ["eu"], "trains_on_api_data": true }
        }))
        .expect("providers")
    }

    fn prices() -> PriceBook {
        let entry = |model: &str, out: i64| PriceEntry {
            model: model.into(),
            input_per_m: Decimal::new(3, 0),
            output_per_m: Decimal::new(out, 0),
            cache_read_per_m: Decimal::ZERO,
            cache_write_per_m: Decimal::ZERO,
            price_source: "list".into(),
            valid_from: None,
        };
        PriceBook::new(&[
            entry("anthropic/sonnet", 15),
            entry("anthropic/haiku", 5),
            entry("anthropic/opus", 75),
            entry("openai/codex", 10),
            entry("trainer/m", 1),
        ])
    }

    fn classes() -> BTreeMap<String, ClassModels> {
        serde_json::from_value(json!({
            "code": { "primary": "anthropic/sonnet", "fallbacks": ["anthropic/opus", "openai/codex"] },
            "cheap": { "primary": "anthropic/haiku", "fallbacks": ["trainer/m"] }
        }))
        .expect("classes")
    }

    struct World {
        providers: BTreeMap<String, ModelProvider>,
        prices: PriceBook,
        platform: PlatformLayer,
        killed: BTreeSet<String>,
    }

    impl World {
        fn new() -> Self {
            Self {
                providers: providers(),
                prices: prices(),
                platform: PlatformLayer::default(),
                killed: BTreeSet::new(),
            }
        }

        fn catalog(&self) -> Catalog<'_> {
            Catalog {
                providers: &self.providers,
                prices: &self.prices,
                platform: &self.platform,
                killed_providers: &self.killed,
                now: OffsetDateTime::now_utc(),
            }
        }
    }

    /// A7-1: each row narrows one layer; nothing a lower layer says can add a model back.
    #[test]
    fn the_intersection_never_widens() {
        let w = World::new();
        let cls = classes();
        let any = Instance {
            classes: &cls,
            runtime_providers_callable: &[],
        };
        let tenant_anthropic = InferenceTenantPolicy {
            allowed_model_providers: Some(vec!["anthropic".into()]),
            ..InferenceTenantPolicy::default()
        };
        // The client "allows" openai, which the tenant does not: it stays out.
        let client_openai = InferenceClientPolicy {
            allowed_model_providers: Some(vec!["anthropic".into(), "openai".into()]),
            no_training: false,
            ..InferenceClientPolicy::default()
        };
        let layers = Layers {
            tenant: Some(&tenant_anthropic),
            client: Some(&client_openai),
        };
        let eff = effective(&w.catalog(), &layers, &any);
        assert_eq!(eff["code"], vec!["anthropic/sonnet", "anthropic/opus"]);
        assert_eq!(eff["cheap"], vec!["anthropic/haiku"]);
        let cases: Vec<(&str, Layers<'_>, Result<(), Unusable>)> = vec![
            ("openai/codex", Layers::default(), Ok(())),
            ("openai/codex", layers, Err(Unusable::Excluded)),
            ("anthropic/none", Layers::default(), Err(Unusable::Unpriced)),
            ("nobody/m", Layers::default(), Err(Unusable::Provider)),
            ("bare", Layers::default(), Err(Unusable::Provider)),
        ];
        for (model, layers, want) in cases {
            assert_eq!(usable(model, &w.catalog(), &layers, &any), want, "{model}");
        }
    }

    #[test]
    fn each_layer_has_a_known_bad_control() {
        let mut w = World::new();
        let cls = classes();
        let any = Instance {
            classes: &cls,
            runtime_providers_callable: &[],
        };
        let tenant = |p: InferenceTenantPolicy| p;
        let excluded = tenant(InferenceTenantPolicy {
            data_exclusions: vec!["anthropic/opus".into()],
            ..InferenceTenantPolicy::default()
        });
        let price_cap = tenant(InferenceTenantPolicy {
            max_list_price_usd_per_mtok: Some(Decimal::new(20, 0)),
            ..InferenceTenantPolicy::default()
        });
        let only_sonnet = tenant(InferenceTenantPolicy {
            allowed_models: Some(vec!["anthropic/sonnet".into()]),
            ..InferenceTenantPolicy::default()
        });
        for t in [&excluded, &price_cap, &only_sonnet] {
            let l = Layers {
                tenant: Some(t),
                client: None,
            };
            assert_eq!(
                usable("anthropic/opus", &w.catalog(), &l, &any),
                Err(Unusable::Excluded),
                "{t:?}"
            );
            assert_eq!(usable("anthropic/sonnet", &w.catalog(), &l, &any), Ok(()));
        }
        let eu_strict = InferenceClientPolicy {
            allowed_regions: Some(vec!["eu".into()]),
            no_training: true,
            ..InferenceClientPolicy::default()
        };
        let l = Layers {
            tenant: None,
            client: Some(&eu_strict),
        };
        assert_eq!(usable("anthropic/sonnet", &w.catalog(), &l, &any), Ok(()));
        assert_eq!(
            usable("openai/codex", &w.catalog(), &l, &any),
            Err(Unusable::Excluded),
            "no eu region"
        );
        assert_eq!(
            usable("trainer/m", &w.catalog(), &l, &any),
            Err(Unusable::Excluded),
            "trains on API data"
        );
        let callable = ["openai".to_owned()];
        let runtime = Instance {
            classes: &cls,
            runtime_providers_callable: &callable,
        };
        assert_eq!(
            usable(
                "anthropic/sonnet",
                &w.catalog(),
                &Layers::default(),
                &runtime
            ),
            Err(Unusable::Runtime)
        );
        w.platform.allowed_model_providers = Some(vec!["openai".into()]);
        assert_eq!(
            usable("anthropic/sonnet", &w.catalog(), &Layers::default(), &any),
            Err(Unusable::Excluded),
            "the platform layer"
        );
        w.platform = PlatformLayer::default();
        w.killed.insert("anthropic".into());
        assert_eq!(
            usable("anthropic/sonnet", &w.catalog(), &Layers::default(), &any),
            Err(Unusable::Excluded),
            "a provider kill switch"
        );
    }

    #[test]
    fn registration_refuses_an_empty_class_with_its_reason() {
        let w = World::new();
        let cls: BTreeMap<String, ClassModels> = serde_json::from_value(json!({
            "code": { "primary": "anthropic/unpriced", "fallbacks": [] }
        }))
        .expect("classes");
        let inst = Instance {
            classes: &cls,
            runtime_providers_callable: &[],
        };
        assert_eq!(
            check_classes(&w.catalog(), &Layers::default(), &inst),
            Err(("code".into(), Unusable::Unpriced))
        );
        let ok = classes();
        let inst = Instance {
            classes: &ok,
            runtime_providers_callable: &[],
        };
        assert_eq!(
            check_classes(&w.catalog(), &Layers::default(), &inst),
            Ok(())
        );
    }

    #[test]
    fn routing_substitutes_and_keeps_fallbacks_on_the_wire() {
        let w = World::new();
        let cls = classes();
        let inst = Instance {
            classes: &cls,
            runtime_providers_callable: &[],
        };
        let eff = effective(&w.catalog(), &Layers::default(), &inst);
        let r = route("sonnet", "code", &eff, &w.providers, Wire::Anthropic, false).expect("route");
        assert_eq!(r.chain, vec!["anthropic/sonnet", "anthropic/opus"]);
        assert_eq!(r.substituted_from, None);
        // `cheap` models are allowed beside the class (Claude Code's small model).
        let r = route("haiku", "code", &eff, &w.providers, Wire::Anthropic, false).expect("route");
        assert_eq!(r.chain, vec!["anthropic/haiku"]);
        let r = route(
            "claude-9",
            "code",
            &eff,
            &w.providers,
            Wire::Anthropic,
            false,
        )
        .expect("route");
        assert_eq!(r.chain[0], "anthropic/sonnet");
        assert_eq!(r.substituted_from.as_deref(), Some("claude-9"));
        let r = route("codex", "code", &eff, &w.providers, Wire::Openai, false).expect("route");
        assert_eq!(r.chain, vec!["openai/codex"]);
        // Past the budget under `downgrade_class`: the cheap class only.
        let r = route("sonnet", "code", &eff, &w.providers, Wire::Anthropic, true).expect("route");
        assert_eq!(r.chain[0], "anthropic/haiku");
        // No model of the class on that wire.
        let only_openai: BTreeMap<String, Vec<String>> =
            BTreeMap::from([("code".to_owned(), vec!["openai/codex".to_owned()])]);
        assert!(
            route(
                "x",
                "code",
                &only_openai,
                &w.providers,
                Wire::Anthropic,
                false
            )
            .is_none()
        );
    }
}
