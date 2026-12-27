//! Where a build runs (decisions 2 and 4): the builders an executor offers, the workspace's
//! placement setting, and the choice among them.
//!
//! Builders come in tiers, tried in order: the workspace's **builder nodes**, then a **builder
//! cluster** it attached, then **Ever-managed builders**, then — only when the workspace allows it —
//! **the resource's own target**, capped. The first tier with a builder that can build the needed
//! architectures is the one used: when all of its builders are busy, the build waits for a slot
//! there rather than spilling to the next tier (a busy builder node never sends a build to the
//! target that serves traffic). Within the tier: the builder that last built the resource (its
//! cache is warm), then the least loaded, ties broken by the caller's random pick.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Where a builder comes from, in decision 2's order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuilderTier {
    /// A node or pool of the workspace with the `build` capability and `ever.role=builder`.
    Node,
    /// A Kubernetes cluster the workspace attached and marked for builds.
    Cluster,
    /// An Ever-managed builder (dedicated rented servers, never serving workloads).
    Managed,
    /// The target the resource runs on, with the build capped (the fallback).
    Target,
}

impl BuilderTier {
    /// Every tier, in order.
    pub const ALL: [Self; 4] = [Self::Node, Self::Cluster, Self::Managed, Self::Target];
}

/// A builder an executor offers to a workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuilderInfo {
    /// Its id: the node or pool target id, the cluster target id, or the managed builder's id.
    pub id: String,
    /// The executor kind that runs builds there (`node`, `kubernetes`, `fake`).
    pub executor: String,
    /// Its tier.
    pub tier: BuilderTier,
    /// The architectures it builds natively (`amd64`, `arm64`).
    pub arch: Vec<String>,
    /// Builds it runs at once (decision 4's slots).
    pub slots: u32,
    /// It may run untrusted builds (spec 033 / H12 decision 11): a builder node labelled
    /// `ever.untrusted-builds=true`, isolated per workspace. Ever-managed builders always may.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolated: bool,
}

/// The workspace setting `builds.placement` (decision 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Placement {
    /// The workspace's own builders only: nodes and clusters.
    Own,
    /// Own builders, then Ever-managed ones.
    Ever,
    /// Own builders, then Ever-managed ones, then the resource's target, capped.
    #[default]
    TargetFallback,
}

impl Placement {
    /// Whether builders of `tier` may run the workspace's builds.
    #[must_use]
    pub const fn allows(self, tier: BuilderTier) -> bool {
        match tier {
            BuilderTier::Node | BuilderTier::Cluster => true,
            BuilderTier::Managed => matches!(self, Self::Ever | Self::TargetFallback),
            BuilderTier::Target => matches!(self, Self::TargetFallback),
        }
    }

    /// The setting's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Own => "own",
            Self::Ever => "ever",
            Self::TargetFallback => "target-fallback",
        }
    }

    /// Parses a setting's name.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        [Self::Own, Self::Ever, Self::TargetFallback]
            .into_iter()
            .find(|p| p.as_str() == s)
    }
}

/// What a build needs from its builder.
#[derive(Debug, Clone, Copy)]
pub struct Need<'a> {
    /// The architectures it builds for (`amd64`, `arm64`): the builder builds them all.
    pub arch: &'a [String],
    /// The workspace's placement setting.
    pub placement: Placement,
    /// The target the resource is placed on: the only builder of the `Target` tier it may use.
    pub target: Option<&'a str>,
    /// The builder that last built the resource.
    pub affinity: Option<&'a str>,
    /// An untrusted build (spec 033 / H12 decision 11): only an isolated or Ever-managed builder
    /// runs it, never the target.
    pub untrusted: bool,
}

/// The scheduler's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// Run on this builder, in this slot.
    Run {
        /// The builder.
        builder: BuilderInfo,
        /// The free slot claimed.
        slot: u32,
    },
    /// The tier to use has builders, all busy: wait for a slot.
    Wait {
        /// The tier waited on.
        tier: BuilderTier,
    },
    /// No builder may build this, in words for a person.
    NoBuilder(String),
}

/// Whether `builder` can build what `need` asks, in its tier.
fn eligible(builder: &BuilderInfo, need: &Need<'_>) -> bool {
    builder.slots > 0
        && need.placement.allows(builder.tier)
        && need.arch.iter().all(|a| builder.arch.contains(a))
        && (builder.tier != BuilderTier::Target || need.target == Some(builder.id.as_str()))
        && (!need.untrusted || may_run_untrusted(builder))
}

/// Whether a builder may run an untrusted build: Ever-managed, or labelled isolated (never the
/// target fallback).
fn may_run_untrusted(builder: &BuilderInfo) -> bool {
    builder.tier == BuilderTier::Managed
        || (builder.isolated && builder.tier != BuilderTier::Target)
}

/// The lowest slot of `builder` not in `used`.
fn free_slot(builder: &BuilderInfo, used: Option<&BTreeSet<u32>>) -> Option<u32> {
    (0..builder.slots).find(|s| used.is_none_or(|u| !u.contains(s)))
}

/// Chooses where a build runs. `used` holds the claimed slots per builder id; `pick(n)` answers
/// an index below `n` for ties (random in production, fixed in tests).
#[must_use]
pub fn choose(
    builders: &[BuilderInfo],
    used: &BTreeMap<String, BTreeSet<u32>>,
    need: &Need<'_>,
    pick: impl FnOnce(usize) -> usize,
) -> Choice {
    let Some(tier) = BuilderTier::ALL
        .into_iter()
        .find(|t| builders.iter().any(|b| b.tier == *t && eligible(b, need)))
    else {
        return Choice::NoBuilder(no_builder(builders, need));
    };
    let free: Vec<(&BuilderInfo, u32)> = builders
        .iter()
        .filter(|b| b.tier == tier && eligible(b, need))
        .filter_map(|b| free_slot(b, used.get(&b.id)).map(|s| (b, s)))
        .collect();
    if free.is_empty() {
        return Choice::Wait { tier };
    }
    if let Some(warm) = need.affinity
        && let Some((b, s)) = free.iter().find(|(b, _)| b.id == warm)
    {
        return Choice::Run {
            builder: (*b).clone(),
            slot: *s,
        };
    }
    // Least loaded: the smallest share of slots in use (compared as cross products).
    let load = |b: &BuilderInfo| -> (u64, u64) {
        let n = used.get(&b.id).map_or(0, BTreeSet::len);
        (u64::try_from(n).unwrap_or(u64::MAX), u64::from(b.slots))
    };
    let lighter = |a: (u64, u64), b: (u64, u64)| a.0 * b.1 < b.0 * a.1;
    let best = free
        .iter()
        .map(|(b, _)| load(b))
        .reduce(|a, b| if lighter(b, a) { b } else { a })
        .unwrap_or((0, 1));
    let equally_light: Vec<&(&BuilderInfo, u32)> = free
        .iter()
        .filter(|(b, _)| {
            let l = load(b);
            !lighter(best, l) && !lighter(l, best)
        })
        .collect();
    let (b, s) = equally_light[pick(equally_light.len()).min(equally_light.len() - 1)];
    Choice::Run {
        builder: (*b).clone(),
        slot: *s,
    }
}

/// Why nothing may build: the words the deployment and the console show.
fn no_builder(builders: &[BuilderInfo], need: &Need<'_>) -> String {
    let arch = need.arch.join(", ");
    if need.untrusted && !builders.iter().any(may_run_untrusted) {
        return "no-builder: an untrusted build (a preview of a fork's pull request) runs only on \
             an isolated builder; label a builder node ever.untrusted-builds=true, or allow \
             Ever-managed builders"
            .to_owned();
    }
    if builders.iter().any(|b| need.placement.allows(b.tier)) {
        return format!(
            "no-builder: no builder of this workspace builds {arch}; add a builder node of that architecture"
        );
    }
    match need.placement {
        Placement::Own => "no-builder: this workspace builds on its own builders and has none; \
             add a node with the label ever.role=builder, attach a builder cluster, or allow \
             Ever-managed builders"
            .to_owned(),
        Placement::Ever => "no-builder: this workspace has no builder and no Ever-managed \
             builder is available; add a node with the label ever.role=builder"
            .to_owned(),
        Placement::TargetFallback => "no-builder: this workspace has no builder and the \
             resource's target cannot build; add a node with the label ever.role=builder"
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{BuilderInfo, BuilderTier, Choice, Need, Placement, choose};

    fn builder(id: &str, tier: BuilderTier, arch: &[&str], slots: u32) -> BuilderInfo {
        BuilderInfo {
            id: id.into(),
            executor: "fake".into(),
            tier,
            arch: arch.iter().map(|a| (*a).to_owned()).collect(),
            slots,
            isolated: false,
        }
    }

    fn amd64() -> Vec<String> {
        vec!["amd64".into()]
    }

    #[test]
    fn a_workspace_without_builders_gets_a_clear_error_and_one_builder_fixes_it() {
        let arch = amd64();
        let need = Need {
            arch: &arch,
            placement: Placement::Own,
            target: Some("tgt_web"),
            affinity: None,
            untrusted: false,
        };
        // The target could build, but `own` does not allow it.
        let only_target = [builder("tgt_web", BuilderTier::Target, &["amd64"], 1)];
        let Choice::NoBuilder(why) = choose(&only_target, &BTreeMap::new(), &need, |_| 0) else {
            panic!("a target is no builder under `own`");
        };
        assert!(
            why.starts_with("no-builder:") && why.contains("ever.role=builder"),
            "{why}"
        );
        // Control: one builder node added.
        let with_node = [
            only_target[0].clone(),
            builder("node_b1", BuilderTier::Node, &["amd64"], 2),
        ];
        assert_eq!(
            choose(&with_node, &BTreeMap::new(), &need, |_| 0),
            Choice::Run {
                builder: with_node[1].clone(),
                slot: 0
            }
        );
    }

    #[test]
    fn a_busy_tier_waits_and_the_warm_builder_wins() {
        let arch = amd64();
        let builders = [
            builder("node_a", BuilderTier::Node, &["amd64"], 1),
            builder("node_b", BuilderTier::Node, &["amd64", "arm64"], 2),
            builder("managed_1", BuilderTier::Managed, &["amd64"], 4),
        ];
        let need = Need {
            arch: &arch,
            placement: Placement::Ever,
            target: None,
            affinity: Some("node_b"),
            untrusted: false,
        };
        let mut used = BTreeMap::new();
        used.insert("node_b".to_owned(), BTreeSet::from([0]));
        // node_b is warm and has slot 1 free.
        assert!(matches!(
            choose(&builders, &used, &need, |_| 0),
            Choice::Run { builder, slot: 1 } if builder.id == "node_b"
        ));
        // Both nodes full: wait on the node tier, never spill to the managed builder.
        used.insert("node_a".to_owned(), BTreeSet::from([0]));
        used.insert("node_b".to_owned(), BTreeSet::from([0, 1]));
        assert_eq!(
            choose(&builders, &used, &need, |_| 0),
            Choice::Wait {
                tier: BuilderTier::Node
            }
        );
    }

    #[test]
    fn the_target_builds_only_its_own_resource_and_only_when_allowed() {
        let arch = amd64();
        let builders = [
            builder("tgt_other", BuilderTier::Target, &["amd64"], 1),
            builder("tgt_web", BuilderTier::Target, &["amd64"], 1),
        ];
        let need = |placement| Need {
            arch: &arch,
            placement,
            target: Some("tgt_web"),
            affinity: Some("tgt_other"),
            untrusted: false,
        };
        assert!(matches!(
            choose(&builders, &BTreeMap::new(), &need(Placement::TargetFallback), |_| 0),
            Choice::Run { builder, .. } if builder.id == "tgt_web"
        ));
        assert!(matches!(
            choose(&builders, &BTreeMap::new(), &need(Placement::Ever), |_| 0),
            Choice::NoBuilder(_)
        ));
    }

    #[test]
    fn an_untrusted_build_runs_only_on_an_isolated_or_managed_builder() {
        let arch = amd64();
        let need = |untrusted| Need {
            arch: &arch,
            placement: Placement::TargetFallback,
            target: Some("tgt_web"),
            affinity: None,
            untrusted,
        };
        let plain = [
            builder("node_b1", BuilderTier::Node, &["amd64"], 2),
            builder("tgt_web", BuilderTier::Target, &["amd64"], 1),
        ];
        assert!(matches!(
            choose(&plain, &BTreeMap::new(), &need(false), |_| 0),
            Choice::Run { .. }
        ));
        let Choice::NoBuilder(why) = choose(&plain, &BTreeMap::new(), &need(true), |_| 0) else {
            panic!("an untrusted build on a builder that is not isolated");
        };
        assert!(
            why.starts_with("no-builder:") && why.contains("ever.untrusted-builds=true"),
            "{why}"
        );
        // Control: one isolated builder node takes it.
        let mut isolated = builder("node_iso", BuilderTier::Node, &["amd64"], 1);
        isolated.isolated = true;
        let with_isolated = [plain[0].clone(), plain[1].clone(), isolated];
        assert!(matches!(
            choose(&with_isolated, &BTreeMap::new(), &need(true), |_| 0),
            Choice::Run { builder, .. } if builder.id == "node_iso"
        ));
        // A target is never isolated enough, whatever it says.
        let mut target = builder("tgt_web", BuilderTier::Target, &["amd64"], 1);
        target.isolated = true;
        assert!(matches!(
            choose(&[target], &BTreeMap::new(), &need(true), |_| 0),
            Choice::NoBuilder(_)
        ));
        let managed = [builder("mgd_1", BuilderTier::Managed, &["amd64"], 1)];
        assert!(matches!(
            choose(&managed, &BTreeMap::new(), &need(true), |_| 0),
            Choice::Run { builder, .. } if builder.id == "mgd_1"
        ));
    }

    /// A small deterministic generator, so the property test needs no new dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// A-H11-4: whatever the builders, loads and settings, no build runs outside decision 2's order.
    #[test]
    fn no_build_ever_runs_outside_the_placement_order() {
        let tiers = BuilderTier::ALL;
        let arches = ["amd64", "arm64"];
        let placements = [Placement::Own, Placement::Ever, Placement::TargetFallback];
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for case in 0..5_000 {
            let n = rng.below(7);
            let builders: Vec<BuilderInfo> = (0..n)
                .map(|i| {
                    let tier = tiers[usize::try_from(rng.below(4)).unwrap()];
                    let arch: Vec<&str> = match rng.below(3) {
                        0 => vec!["amd64"],
                        1 => vec!["arm64"],
                        _ => vec!["amd64", "arm64"],
                    };
                    let id = if tier == BuilderTier::Target && rng.below(2) == 0 {
                        "tgt_web".to_owned()
                    } else {
                        format!("b{i}")
                    };
                    builder(&id, tier, &arch, u32::try_from(rng.below(3)).unwrap())
                })
                .collect();
            let mut used: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
            for b in &builders {
                for s in 0..b.slots {
                    if rng.below(2) == 0 {
                        used.entry(b.id.clone()).or_default().insert(s);
                    }
                }
            }
            let want: Vec<String> = match rng.below(3) {
                0 => vec!["amd64".into()],
                1 => vec!["arm64".into()],
                _ => vec!["amd64".into(), "arm64".into()],
            };
            let placement = placements[usize::try_from(rng.below(3)).unwrap()];
            let affinity = format!("b{}", rng.below(7));
            let need = Need {
                arch: &want,
                placement,
                target: Some("tgt_web"),
                affinity: Some(&affinity),
                untrusted: false,
            };
            let can = |b: &BuilderInfo| {
                b.slots > 0
                    && placement.allows(b.tier)
                    && want.iter().all(|a| b.arch.contains(a))
                    && (b.tier != BuilderTier::Target || b.id == "tgt_web")
            };
            let first = tiers
                .into_iter()
                .find(|t| builders.iter().any(|b| b.tier == *t && can(b)));
            let pick = usize::try_from(rng.below(5)).unwrap();
            match choose(&builders, &used, &need, |n| pick % n) {
                Choice::Run { builder, slot } => {
                    assert!(
                        can(&builder),
                        "case {case}: an ineligible builder {builder:?}"
                    );
                    assert_eq!(Some(builder.tier), first, "case {case}: not the first tier");
                    assert!(slot < builder.slots, "case {case}");
                    assert!(
                        !used.get(&builder.id).is_some_and(|u| u.contains(&slot)),
                        "case {case}: a used slot"
                    );
                    if builder.tier == BuilderTier::Target {
                        assert_eq!(placement, Placement::TargetFallback, "case {case}");
                        assert_eq!(builder.id, "tgt_web", "case {case}");
                    }
                }
                Choice::Wait { tier } => assert_eq!(Some(tier), first, "case {case}"),
                Choice::NoBuilder(why) => {
                    assert_eq!(first, None, "case {case}: a builder was there");
                    assert!(why.starts_with("no-builder:"), "case {case}");
                }
            }
            let _ = arches;
        }
    }
}
