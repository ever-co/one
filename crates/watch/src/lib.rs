//! `ever-one-watch` — Ever Zero's data-repo watch decision, ported to Rust.
//!
//! Rule R100 allows a Rust port of `decide()` **only** behind a conformance suite generated from
//! the framework's own `decision.test.ts`, pinned to a Zero version. This crate is that port: the
//! same path → signal table ([`DEFAULT_STRUCTURAL_PATHS`]), the same classification (content /
//! structural / mixed, new-route, coarse fallback), the same action mapping (content ⇒ revalidate
//! with `data:<key>` tags; structural/mixed ⇒ re-bake by hook *name*), and the tests below are
//! those vectors, case for case.
//!
//! Pinned to `ever-co/zero` `packages/runtime/src/watch/decision.ts` at commit `94e824c`
//! ([`ZERO_PIN`]). When Zero changes the policy, re-port and re-generate the vectors.

#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        reason = "assertions in tests are the point; a failed expect IS the test failing"
    )
)]

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// The Zero commit this port and its vectors follow.
pub const ZERO_PIN: &str = "94e824c";

/// Why a change needs a re-bake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StructuralReason {
    /// A content file no existing route grounds on.
    NewRoute,
    /// `ever.yml` / `ever.yaml`.
    #[serde(rename = "ever.yml")]
    EverYml,
    /// `.ever/kit/`.
    KitAsset,
    /// `.ever/instructions/` (safety default).
    Instructions,
    /// `.ever/skills/` (safety default).
    Skills,
    /// `.ever/traffic/` (demand summary shift).
    HotSetShift,
}

/// The diff class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffClass {
    /// Content only.
    Content,
    /// Structural only.
    Structural,
    /// Both.
    Mixed,
}

/// A verified push, as the decision sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushEvent {
    /// Head commit.
    pub head_sha: String,
    /// Added paths.
    pub added: Vec<String>,
    /// Modified paths.
    pub modified: Vec<String>,
    /// Removed paths.
    pub removed: Vec<String>,
}

/// The classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffClassification {
    /// Class.
    pub class: DiffClass,
    /// Routes to refresh.
    pub touched_routes: Vec<String>,
    /// Content data keys that changed.
    pub changed_data_keys: Vec<String>,
    /// Why structural, when it is.
    pub structural_reasons: Option<Vec<StructuralReason>>,
}

/// The action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ReRenderAction {
    /// Precise revalidation, no build.
    Revalidate {
        /// `data:<key>` tags.
        tags: Vec<String>,
        /// Route paths.
        paths: Vec<String>,
        /// The head data version.
        #[serde(rename = "dataVersion")]
        data_version: String,
    },
    /// Re-bake through the deploy hook, referenced by name.
    Rebake {
        /// Deploy-hook secret *name*.
        #[serde(rename = "deployHookRef")]
        deploy_hook_ref: String,
        /// The commit to bake.
        #[serde(rename = "forSha")]
        for_sha: String,
    },
}

/// Which routes ground on which data keys.
pub trait RouteDependencyGraph {
    /// Whether the graph is fresh for this data version.
    fn is_known_for(&self, data_version: &str) -> bool;
    /// Routes grounded on a data key.
    fn routes_for_data_key(&self, key: &str) -> Vec<String>;
}

/// A graph that knows nothing: always the coarse fallback (what the platform has until the
/// framework publishes route graphs per deployment).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnknownGraph;

impl RouteDependencyGraph for UnknownGraph {
    fn is_known_for(&self, _: &str) -> bool {
        false
    }
    fn routes_for_data_key(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

/// One row of the path → structural-signal table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StructuralPathRule {
    /// A trailing `/` matches a subtree, otherwise the exact file.
    pub matches: &'static str,
    /// The reason.
    pub reason: StructuralReason,
}

/// The default table, in order (first match wins).
pub const DEFAULT_STRUCTURAL_PATHS: &[StructuralPathRule] = &[
    StructuralPathRule {
        matches: "ever.yml",
        reason: StructuralReason::EverYml,
    },
    StructuralPathRule {
        matches: "ever.yaml",
        reason: StructuralReason::EverYml,
    },
    StructuralPathRule {
        matches: ".ever/kit/",
        reason: StructuralReason::KitAsset,
    },
    StructuralPathRule {
        matches: ".ever/instructions/",
        reason: StructuralReason::Instructions,
    },
    StructuralPathRule {
        matches: ".ever/skills/",
        reason: StructuralReason::Skills,
    },
    StructuralPathRule {
        matches: ".ever/traffic/",
        reason: StructuralReason::HotSetShift,
    },
];

/// Classification knobs (all optional; defaults are the established policy).
#[derive(Debug, Clone)]
pub struct ClassifyOptions<'a> {
    /// The content root (default `content/`).
    pub content_root: &'a str,
    /// The structural table (replaces the default when given).
    pub structural_paths: &'a [StructuralPathRule],
}

impl Default for ClassifyOptions<'_> {
    fn default() -> Self {
        Self {
            content_root: "content/",
            structural_paths: DEFAULT_STRUCTURAL_PATHS,
        }
    }
}

/// A malformed input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DecisionError(pub String);

fn normalize(path: &str) -> String {
    let p = path.replace('\\', "/");
    p.strip_prefix("./")
        .or_else(|| p.strip_prefix('/'))
        .unwrap_or(&p)
        .to_owned()
}

fn as_prefix(root: &str) -> String {
    if root.ends_with('/') {
        root.to_owned()
    } else {
        format!("{root}/")
    }
}

fn structural_reason(path: &str, rules: &[StructuralPathRule]) -> Option<StructuralReason> {
    let p = normalize(path);
    rules
        .iter()
        .find(|r| {
            if r.matches.ends_with('/') {
                p.starts_with(r.matches)
            } else {
                p == r.matches
            }
        })
        .map(|r| r.reason)
}

fn coarse_route(path: &str, content_root: &str) -> String {
    let prefix = as_prefix(content_root);
    let rel = normalize(path);
    let p = rel.strip_prefix(prefix.as_str()).unwrap_or(&rel);
    let seg = p.split('/').next().unwrap_or_default();
    let name = match seg.rfind('.') {
        Some(dot)
            if seg[dot + 1..].chars().all(|c| c.is_ascii_alphanumeric()) && dot + 1 < seg.len() =>
        {
            &seg[..dot]
        }
        _ => seg,
    };
    if name.is_empty() || name == "index" {
        "/".into()
    } else {
        format!("/{name}")
    }
}

/// Insertion-ordered set (the TS code builds `Set`s and spreads them in insertion order).
#[derive(Default)]
struct Ordered(Vec<String>);

impl Ordered {
    fn add(&mut self, v: String) {
        if !self.0.contains(&v) {
            self.0.push(v);
        }
    }
}

/// Classifies a verified push (Table 39).
///
/// # Errors
/// [`DecisionError`] for an empty head sha (the TS `assertValidPush`).
pub fn classify(
    push: &PushEvent,
    deps: &dyn RouteDependencyGraph,
    options: &ClassifyOptions<'_>,
) -> Result<DiffClassification, DecisionError> {
    if push.head_sha.is_empty() {
        return Err(DecisionError(
            "PushEvent.headSha must be a non-empty string.".into(),
        ));
    }
    let content_prefix = as_prefix(options.content_root);
    let all = push.added.iter().chain(&push.modified).chain(&push.removed);
    let mut reasons: Vec<StructuralReason> = Vec::new();
    let mut keys = Ordered::default();
    let mut routes = Ordered::default();
    let mut saw_content = false;
    let graph_known = deps.is_known_for(&push.head_sha);
    let add_reason = |r: StructuralReason, reasons: &mut Vec<StructuralReason>| {
        if !reasons.contains(&r) {
            reasons.push(r);
        }
    };

    for file in all {
        if let Some(reason) = structural_reason(file, options.structural_paths) {
            add_reason(reason, &mut reasons);
            continue;
        }
        let normalized = normalize(file);
        if normalized.starts_with(&content_prefix) {
            keys.add(normalized.clone());
            if graph_known {
                let found = deps.routes_for_data_key(&normalized);
                if found.is_empty() {
                    add_reason(StructuralReason::NewRoute, &mut reasons);
                    continue;
                }
                for r in found {
                    routes.add(r);
                }
            } else {
                routes.add(coarse_route(file, options.content_root));
            }
            saw_content = true;
        } else {
            add_reason(StructuralReason::NewRoute, &mut reasons);
        }
    }

    let structural = !reasons.is_empty();
    let class = match (structural, saw_content) {
        (false, _) => DiffClass::Content,
        (true, true) => DiffClass::Mixed,
        (true, false) => DiffClass::Structural,
    };
    Ok(DiffClassification {
        class,
        touched_routes: routes.0,
        changed_data_keys: keys.0,
        structural_reasons: structural.then_some(reasons),
    })
}

/// Maps a classification to exactly one action.
///
/// # Errors
/// [`DecisionError`] when a re-bake has no deploy-hook name.
pub fn decide_action(
    push: &PushEvent,
    classification: &DiffClassification,
    deploy_hook_ref: &str,
) -> Result<ReRenderAction, DecisionError> {
    if classification.class == DiffClass::Content {
        return Ok(ReRenderAction::Revalidate {
            tags: classification
                .changed_data_keys
                .iter()
                .map(|k| format!("data:{k}"))
                .collect(),
            paths: classification.touched_routes.clone(),
            data_version: push.head_sha.clone(),
        });
    }
    if deploy_hook_ref.is_empty() {
        return Err(DecisionError(
            "decideAction: a structural/mixed re-bake requires secrets.deployHookUrlRef".into(),
        ));
    }
    Ok(ReRenderAction::Rebake {
        deploy_hook_ref: deploy_hook_ref.to_owned(),
        for_sha: push.head_sha.clone(),
    })
}

/// The full decision: classify, then act.
///
/// # Errors
/// As [`classify`] and [`decide_action`].
pub fn decide(
    push: &PushEvent,
    deps: &dyn RouteDependencyGraph,
    deploy_hook_ref: &str,
    options: &ClassifyOptions<'_>,
) -> Result<ReRenderAction, DecisionError> {
    decide_action(push, &classify(push, deps, options)?, deploy_hook_ref)
}

/// Every distinct structural reason, sorted (for logs and the audit row).
#[must_use]
pub fn reasons_of(c: &DiffClassification) -> BTreeSet<StructuralReason> {
    c.structural_reasons.iter().flatten().copied().collect()
}

/// Conformance vectors from Zero's `decision.test.ts` (same fixtures, same expectations).
#[cfg(test)]
mod conformance {
    use super::{
        ClassifyOptions, DEFAULT_STRUCTURAL_PATHS, DiffClass, PushEvent, ReRenderAction,
        RouteDependencyGraph, StructuralPathRule, StructuralReason, UnknownGraph, classify, decide,
        decide_action,
    };

    const HOOK: &str = "DEPLOY_HOOK_URL";

    struct Known;
    impl RouteDependencyGraph for Known {
        fn is_known_for(&self, _: &str) -> bool {
            true
        }
        fn routes_for_data_key(&self, k: &str) -> Vec<String> {
            if k == "content/about.md" {
                vec!["/about".into()]
            } else {
                Vec::new()
            }
        }
    }

    fn push(head: &str, added: &[&str], modified: &[&str]) -> PushEvent {
        PushEvent {
            head_sha: head.into(),
            added: added.iter().map(|s| (*s).to_owned()).collect(),
            modified: modified.iter().map(|s| (*s).to_owned()).collect(),
            removed: Vec::new(),
        }
    }

    fn d() -> ClassifyOptions<'static> {
        ClassifyOptions::default()
    }

    #[test]
    fn content_edit_on_a_known_route() {
        let c = classify(&push("sha-1", &[], &["content/about.md"]), &Known, &d()).unwrap();
        assert_eq!(c.class, DiffClass::Content);
        assert_eq!(c.changed_data_keys, ["content/about.md"]);
        assert_eq!(c.touched_routes, ["/about"]);
        assert_eq!(c.structural_reasons, None);
    }

    #[test]
    fn unknown_graph_falls_back_to_the_coarse_route() {
        let c = classify(
            &push("sha-1", &[], &["content/blog/post.md"]),
            &UnknownGraph,
            &d(),
        )
        .unwrap();
        assert_eq!(c.class, DiffClass::Content);
        assert_eq!(c.touched_routes, ["/blog"]);
    }

    #[test]
    fn content_under_no_route_is_a_new_route() {
        let c = classify(&push("sha-1", &["content/brand-new.md"], &[]), &Known, &d()).unwrap();
        assert_eq!(c.class, DiffClass::Structural);
        assert!(
            c.structural_reasons
                .unwrap()
                .contains(&StructuralReason::NewRoute)
        );
    }

    #[test]
    fn ever_yml_and_ever_yaml_are_structural() {
        for f in ["ever.yml", "ever.yaml"] {
            let c = classify(&push("sha-1", &[], &[f]), &Known, &d()).unwrap();
            assert!(
                c.structural_reasons
                    .unwrap()
                    .contains(&StructuralReason::EverYml)
            );
        }
    }

    #[test]
    fn content_plus_structural_is_mixed() {
        let c = classify(
            &push("sha-1", &[], &["content/about.md", "ever.yml"]),
            &Known,
            &d(),
        )
        .unwrap();
        assert_eq!(c.class, DiffClass::Mixed);
        assert_eq!(c.changed_data_keys, ["content/about.md"]);
        assert!(
            c.structural_reasons
                .unwrap()
                .contains(&StructuralReason::EverYml)
        );
    }

    #[test]
    fn paths_are_normalised() {
        let c = classify(&push("sha-1", &[], &[".\\content\\about.md"]), &Known, &d()).unwrap();
        assert_eq!(c.class, DiffClass::Content);
        assert_eq!(c.changed_data_keys, ["content/about.md"]);
    }

    #[test]
    fn every_default_structural_subtree_maps() {
        for (file, reason) in [
            (".ever/kit/logo.svg", StructuralReason::KitAsset),
            (
                ".ever/instructions/voice.md",
                StructuralReason::Instructions,
            ),
            (".ever/skills/quote.md", StructuralReason::Skills),
            (".ever/traffic/summary.json", StructuralReason::HotSetShift),
        ] {
            let c = classify(&push("sha-1", &[], &[file]), &Known, &d()).unwrap();
            assert!(c.structural_reasons.unwrap().contains(&reason), "{file}");
        }
    }

    #[test]
    fn omitting_options_is_the_default_policy() {
        let p = push("sha-1", &[], &["content/about.md"]);
        assert_eq!(
            classify(&p, &Known, &d()).unwrap(),
            classify(&p, &Known, &ClassifyOptions::default()).unwrap()
        );
    }

    #[test]
    fn a_custom_content_root_rehomes_content() {
        for root in ["data/", "data"] {
            let opts = ClassifyOptions {
                content_root: root,
                ..d()
            };
            let c = classify(
                &push("sha-1", &[], &["data/about.md"]),
                &UnknownGraph,
                &opts,
            )
            .unwrap();
            assert_eq!(c.class, DiffClass::Content);
            assert_eq!(c.changed_data_keys, ["data/about.md"]);
            assert_eq!(c.touched_routes, ["/about"]);
        }
    }

    #[test]
    fn extending_the_table_keeps_the_defaults() {
        let mut extra: Vec<StructuralPathRule> = DEFAULT_STRUCTURAL_PATHS.to_vec();
        extra.push(StructuralPathRule {
            matches: "redirects.json",
            reason: StructuralReason::EverYml,
        });
        let opts = ClassifyOptions {
            structural_paths: &extra,
            ..d()
        };
        let c = classify(&push("sha-1", &[], &["redirects.json"]), &Known, &opts).unwrap();
        assert_eq!(c.class, DiffClass::Structural);
        let still = classify(&push("sha-1", &[], &["ever.yml"]), &Known, &opts).unwrap();
        assert!(
            still
                .structural_reasons
                .unwrap()
                .contains(&StructuralReason::EverYml)
        );
    }

    #[test]
    fn content_decides_revalidate_with_data_tags() {
        let a = decide(&push("h1", &[], &["content/about.md"]), &Known, HOOK, &d()).unwrap();
        assert_eq!(
            a,
            ReRenderAction::Revalidate {
                tags: vec!["data:content/about.md".into()],
                paths: vec!["/about".into()],
                data_version: "h1".into(),
            }
        );
    }

    #[test]
    fn structural_decides_rebake_by_hook_name() {
        let a = decide(&push("h2", &[], &["ever.yml"]), &Known, HOOK, &d()).unwrap();
        assert_eq!(
            a,
            ReRenderAction::Rebake {
                deploy_hook_ref: HOOK.into(),
                for_sha: "h2".into()
            }
        );
    }

    #[test]
    fn the_same_head_always_yields_the_same_action() {
        let p = push("stable", &[], &["content/about.md"]);
        assert_eq!(
            decide(&p, &Known, HOOK, &d()),
            decide(&p, &Known, HOOK, &d())
        );
    }

    #[test]
    fn a_rebake_without_a_hook_is_an_error_but_revalidate_is_not() {
        let c = classify(&push("sha-1", &[], &["ever.yml"]), &Known, &d()).unwrap();
        assert!(
            decide_action(&push("sha-1", &[], &[]), &c, "")
                .unwrap_err()
                .0
                .contains("deployHookUrlRef")
        );
        let a = decide(&push("sha-1", &[], &["content/about.md"]), &Known, "", &d()).unwrap();
        assert!(matches!(a, ReRenderAction::Revalidate { .. }));
    }

    #[test]
    fn an_empty_head_sha_is_refused() {
        assert!(
            classify(&push("", &[], &[]), &Known, &d())
                .unwrap_err()
                .0
                .contains("headSha")
        );
    }

    #[test]
    fn actions_serialise_in_zeros_wire_shape() {
        let a = ReRenderAction::Rebake {
            deploy_hook_ref: "R".into(),
            for_sha: "x".into(),
        };
        assert_eq!(
            serde_json::to_value(&a).unwrap(),
            serde_json::json!({"kind": "rebake", "deployHookRef": "R", "forSha": "x"})
        );
    }
}
