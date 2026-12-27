//! Which rules a notice matches (spec 038 / H17 decision 13), and what a person's preferences let
//! through (decision 14). Pure functions over the stored JSON, so the routing matrix is tested
//! without a database.

use std::collections::BTreeMap;

use ever_one_notify_api::{Notice, NoticeState, Severity};
use serde::Deserialize;
use serde_json::Value;

/// A rule's scope: where a notice must be. An empty list matches anything.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Scope {
    /// Project ids.
    pub(crate) projects: Vec<String>,
    /// Environments by id, name (`production`) or kind (`preview`): an alert carries only its
    /// environment's id.
    pub(crate) environments: Vec<String>,
    /// Resource ids.
    pub(crate) resources: Vec<String>,
    /// Labels the subject must carry.
    pub(crate) labels: BTreeMap<String, String>,
}

/// A rule's match: which notices. An empty list matches anything.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Match {
    /// Categories (`deployments`).
    pub(crate) categories: Vec<String>,
    /// Event types; `deployment.*` matches every type of that prefix.
    pub(crate) events: Vec<String>,
    /// The least severity.
    pub(crate) min_severity: Option<Severity>,
    /// Personal rules only: only what the person themself caused, or never.
    pub(crate) actor_is_me: Option<bool>,
}

/// What the router knows about a notice's subject besides the notice: read from the event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Subject {
    /// The environment's name.
    pub(crate) environment_name: Option<String>,
    /// The environment's kind.
    pub(crate) environment_kind: Option<String>,
    /// The subject's labels.
    pub(crate) labels: BTreeMap<String, String>,
}

impl Subject {
    /// Reads the subject's facts from an event's data.
    pub(crate) fn of(data: &Value) -> Self {
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| data.get(*k).and_then(Value::as_str))
                .map(str::to_owned)
        };
        let labels = data
            .get("labels")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            environment_name: text(&["environment_name", "env_name"]),
            environment_kind: text(&["environment_kind", "env_kind"]),
            labels,
        }
    }
}

fn listed(list: &[String], value: Option<&str>) -> bool {
    list.is_empty() || value.is_some_and(|v| list.iter().any(|l| l == v))
}

/// Whether a rule's scope holds the notice.
pub(crate) fn in_scope(scope: &Scope, notice: &Notice, subject: &Subject) -> bool {
    listed(&scope.projects, notice.project.as_deref())
        && listed(&scope.resources, notice.resource.as_deref())
        && (scope.environments.is_empty()
            || scope.environments.iter().any(|e| {
                notice.environment.as_deref() == Some(e.as_str())
                    || subject.environment_name.as_deref() == Some(e.as_str())
                    || subject.environment_kind.as_deref() == Some(e.as_str())
            }))
        && scope
            .labels
            .iter()
            .all(|(k, v)| subject.labels.get(k) == Some(v))
}

/// Whether a rule's `events` entry names `event_type`: the type itself, or `deployment.*` for
/// every type of that prefix.
fn names(entry: &str, event_type: &str) -> bool {
    match entry.strip_suffix(".*") {
        Some(prefix) => event_type
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.')),
        None => entry == event_type,
    }
}

/// Whether a rule's match takes the notice. `me` is the rule's owner when it is a person's. A rule
/// that names the notice's type, or a type it covers, takes it.
pub(crate) fn matches(rule: &Match, notice: &Notice, me: Option<&str>) -> bool {
    let event_ok = rule.events.is_empty()
        || rule
            .events
            .iter()
            .any(|e| names(e, &notice.event_type) || notice.covers.iter().any(|t| names(e, t)));
    let actor_ok = match (rule.actor_is_me, me) {
        (Some(want), Some(me)) => (notice.actor.as_deref() == Some(me)) == want,
        _ => true,
    };
    listed(&rule.categories, Some(&notice.category))
        && event_ok
        && rule.min_severity.is_none_or(|min| notice.severity >= min)
        && actor_ok
}

/// Whether `rule` takes `notice` but for its severity floor, and `notice` is a resolution: it
/// still reaches a channel the rule sends to when that channel was sent the condition's opening,
/// since a resolution is a success and would never pass a critical-only floor.
pub(crate) fn matches_past_floor(rule: &Match, notice: &Notice) -> bool {
    notice.state == NoticeState::Resolved
        && rule.min_severity.is_some_and(|min| notice.severity < min)
        && matches(
            &Match {
                min_severity: None,
                ..rule.clone()
            },
            notice,
            None,
        )
}

/// What a person lets through to them for one notice (decision 14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Allowed {
    /// The inbox.
    pub(crate) in_app: bool,
    /// Email.
    pub(crate) email: bool,
    /// Their browsers: `+push`, or no setting; each device's own floor still applies.
    pub(crate) push: bool,
}

/// A person's preferences as stored.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Preferences {
    /// Per event type or category: `mute`, `in_app`, `in_app+email` or `+push`.
    #[serde(default)]
    pub(crate) per_event: BTreeMap<String, String>,
    /// Projects whose notices they do not want.
    #[serde(default)]
    pub(crate) muted_projects: Vec<String>,
}

/// What a person's preferences let through for `notice`: an event type's setting wins over its
/// category's; without either, what the team's rule sends, and their devices too (`mute`,
/// `in_app` and `in_app+email` keep a notice off them, `+push` lets it on). A notice that covers
/// other types and has no setting of its own lets through what any of them would, each by its own
/// setting or else the category's: muting each of them mutes it. A muted project lets nothing
/// through.
pub(crate) fn allowed(prefs: &Preferences, notice: &Notice) -> Allowed {
    if notice
        .project
        .as_ref()
        .is_some_and(|p| prefs.muted_projects.contains(p))
    {
        return Allowed {
            in_app: false,
            email: false,
            push: false,
        };
    }
    let of = |setting: &str| match setting {
        "mute" => Allowed {
            in_app: false,
            email: false,
            push: false,
        },
        "in_app" => Allowed {
            in_app: true,
            email: false,
            push: false,
        },
        "in_app+email" => Allowed {
            in_app: true,
            email: true,
            push: false,
        },
        _ => Allowed {
            in_app: true,
            email: true,
            push: true,
        },
    };
    if let Some(own) = prefs.per_event.get(&notice.event_type) {
        return of(own.as_str());
    }
    let category = prefs
        .per_event
        .get(&notice.category)
        .map_or("", String::as_str);
    if notice.covers.is_empty() {
        return of(category);
    }
    notice
        .covers
        .iter()
        .map(|t| of(prefs.per_event.get(t).map_or(category, String::as_str)))
        .fold(
            Allowed {
                in_app: false,
                email: false,
                push: false,
            },
            |all, one| Allowed {
                in_app: all.in_app || one.in_app,
                email: all.email || one.email,
                push: all.push || one.push,
            },
        )
}

/// What an event stands for besides its own type: the types its data's `covers` lists that
/// the catalogue (`category_of`) declares in the event's own `category`, once each. A type of
/// another category, an undeclared one, anything but a string and a `covers` that is not a list
/// are refused, and the router logs them, so no plugin reaches the rules about another plugin's
/// events. Returns what it kept and what it refused.
pub(crate) fn covered(
    category: &str,
    data: &Value,
    category_of: impl Fn(&str) -> Option<&'static str>,
) -> (Vec<String>, Vec<String>) {
    let mut kept: Vec<String> = Vec::new();
    let mut refused = Vec::new();
    let listed: &[Value] = match data.get("covers") {
        None => &[],
        Some(Value::Array(list)) => list,
        Some(other) => {
            refused.push(other.to_string());
            &[]
        }
    };
    for value in listed {
        match value.as_str() {
            Some(t) if category_of(t) == Some(category) => {
                if !kept.iter().any(|k| k == t) {
                    kept.push(t.to_owned());
                }
            }
            Some(t) => refused.push(t.to_owned()),
            None => refused.push(value.to_string()),
        }
    }
    (kept, refused)
}

/// Who a team's people channel (`in_app`, `email`) addresses (decision 12): members holding one of
/// `roles`, or `permission`, or the notice's `actor`, or (`members_with_access`) every member who
/// may read the subject. The router keeps only those who may read the subject.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Recipients {
    /// Team roles (`owner`, `admin`).
    pub(crate) roles: Vec<String>,
    /// A permission they hold (`billing:manage`).
    pub(crate) permission: Option<String>,
    /// The person who caused it.
    pub(crate) actor: bool,
    /// Everyone who may read the subject.
    pub(crate) members_with_access: bool,
}

#[cfg(test)]
mod tests {
    use ever_one_notify_api::conformance::samples;
    use ever_one_notify_api::{Notice, Severity};
    use serde_json::json;

    use super::{Allowed, Match, Preferences, Scope, Subject, allowed, covered, in_scope, matches};

    fn failed() -> Notice {
        samples()
            .into_iter()
            .find(|n| n.event_type == "deployment.failed")
            .unwrap_or_else(|| unreachable!())
    }

    /// A scan's summary as the router makes it: it covers the item events it counts.
    fn summary(covers: &[&str]) -> Notice {
        Notice {
            event_type: "discovery.scan.finished".into(),
            category: "discovery".into(),
            project: None,
            covers: covers.iter().map(|t| (*t).to_owned()).collect(),
            ..failed()
        }
    }

    /// A rule that names a type the notice covers, exactly
    /// or by prefix, takes it; a type it does not cover, or a near prefix, does not; the rest of
    /// the match still holds.
    #[test]
    fn a_rule_takes_a_notice_for_a_type_it_covers() {
        let crowd = summary(&["discovery.item.changed", "discovery.item.found"]);
        let rule = |events: &[&str]| Match {
            events: events.iter().map(|e| (*e).to_owned()).collect(),
            ..Match::default()
        };
        assert!(matches(&rule(&["discovery.item.found"]), &crowd, None));
        assert!(matches(&rule(&["discovery.item.*"]), &crowd, None));
        assert!(
            matches(&rule(&["discovery.scan.finished"]), &crowd, None),
            "its own type"
        );
        assert!(
            !matches(&rule(&["discovery.item.gone"]), &crowd, None),
            "a type it does not cover"
        );
        assert!(
            !matches(&rule(&["discovery.ite.*"]), &crowd, None),
            "a near prefix"
        );
        assert!(
            !matches(&rule(&["discovery.item.found"]), &summary(&[]), None),
            "control: a summary that covers nothing"
        );
        let elsewhere = Match {
            categories: vec!["deployments".into()],
            ..rule(&["discovery.item.found"])
        };
        assert!(
            !matches(&elsewhere, &crowd, None),
            "its category still holds"
        );
    }

    /// When a notice has no setting of its own, it lets through what any type it covers
    /// would, each by its own setting or else the category's; its own type's setting wins.
    #[test]
    fn a_preference_for_a_covered_type_decides_for_its_summary() {
        let prefs = |pairs: &[(&str, &str)]| Preferences {
            per_event: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Preferences::default()
        };
        let crowd = summary(&["discovery.item.changed", "discovery.item.found"]);
        let got = |a: Allowed| (a.in_app, a.email);
        assert_eq!(
            got(allowed(
                &prefs(&[("discovery.item.found", "mute")]),
                &summary(&["discovery.item.found"])
            )),
            (false, false),
            "it covers one type, and that type is muted"
        );
        assert_eq!(
            got(allowed(&prefs(&[("discovery.item.found", "mute")]), &crowd)),
            (true, true),
            "a covered type left unset still lets it through: the changes it counts"
        );
        assert_eq!(
            got(allowed(
                &prefs(&[
                    ("discovery.item.found", "mute"),
                    ("discovery.item.changed", "mute")
                ]),
                &crowd
            )),
            (false, false),
            "muting each of them mutes it"
        );
        assert_eq!(
            got(allowed(
                &prefs(&[("discovery", "mute"), ("discovery.item.found", "in_app")]),
                &crowd
            )),
            (true, false),
            "a covered type's own setting wins over the category for it"
        );
        assert_eq!(
            got(allowed(
                &prefs(&[
                    ("discovery.item.found", "mute"),
                    ("discovery.item.changed", "in_app")
                ]),
                &crowd
            )),
            (true, false),
            "together: the inbox"
        );
        assert_eq!(
            got(allowed(
                &prefs(&[
                    ("discovery.item.found", "mute"),
                    ("discovery.scan.finished", "in_app+email")
                ]),
                &crowd
            )),
            (true, true),
            "its own type's setting wins"
        );
        assert_eq!(
            got(allowed(
                &prefs(&[("discovery", "in_app"), ("discovery.item.gone", "mute")]),
                &crowd
            )),
            (true, false),
            "a type it does not cover is not asked: the category decides"
        );
        assert_eq!(
            got(allowed(
                &prefs(&[("discovery.item.found", "mute")]),
                &summary(&[])
            )),
            (true, true),
            "control: a summary that covers nothing"
        );
    }

    /// An event covers only types the catalogue declares in its own category, once
    /// each; another category's type, an undeclared one, a non-string and a non-list are refused.
    #[test]
    fn an_event_covers_only_types_of_its_own_category() {
        let category_of = |t: &str| match t {
            "discovery.item.found" | "discovery.item.gone" => Some("discovery"),
            "deployment.failed" => Some("deployments"),
            _ => None,
        };
        let data = json!({ "covers": ["discovery.item.found", "deployment.failed",
                                      "discovery.item.nope", 7, "discovery.item.found"] });
        let (kept, refused) = covered("discovery", &data, category_of);
        assert_eq!(kept, vec!["discovery.item.found"]);
        assert_eq!(
            refused,
            vec!["deployment.failed", "discovery.item.nope", "7"]
        );
        assert_eq!(
            covered("deployments", &data, category_of).0,
            vec!["deployment.failed"],
            "the other way round"
        );
        assert_eq!(
            covered("discovery", &json!({}), category_of),
            (Vec::new(), Vec::new()),
            "an event that covers nothing"
        );
        assert_eq!(
            covered(
                "discovery",
                &json!({ "covers": "discovery.item.found" }),
                category_of
            ),
            (Vec::new(), vec![r#""discovery.item.found""#.to_owned()]),
            "not a list: refused whole"
        );
    }

    fn production() -> Subject {
        Subject::of(
            &json!({ "environment_name": "production", "environment_kind": "production",
                             "labels": { "team": "payments" } }),
        )
    }

    #[test]
    fn a_rule_matches_by_scope_and_match() {
        let notice = failed();
        let rule: Match = serde_json::from_value(
            json!({ "categories": ["deployments"], "min_severity": "warning" }),
        )
        .unwrap_or_default();
        assert!(matches(&rule, &notice, None));
        let quiet: Match =
            serde_json::from_value(json!({ "min_severity": "critical" })).unwrap_or_default();
        assert!(matches(&quiet, &notice, None), "the sample is critical");
        let other: Match =
            serde_json::from_value(json!({ "categories": ["billing"] })).unwrap_or_default();
        assert!(!matches(&other, &notice, None), "control: another category");
        let prefix: Match =
            serde_json::from_value(json!({ "events": ["deployment.*"] })).unwrap_or_default();
        assert!(matches(&prefix, &notice, None));
        let near: Match =
            serde_json::from_value(json!({ "events": ["deploy.*"] })).unwrap_or_default();
        assert!(
            !matches(&near, &notice, None),
            "a prefix is a whole segment"
        );

        let scope: Scope = serde_json::from_value(
            json!({ "projects": ["prj_1"], "environments": ["production"], "labels": { "team": "payments" } }),
        )
        .unwrap_or_default();
        assert!(in_scope(&scope, &notice, &production()));
        let staging =
            Subject::of(&json!({ "environment_name": "staging", "environment_kind": "custom" }));
        assert!(
            !in_scope(&scope, &notice, &staging),
            "control: another environment"
        );
        let by_kind: Scope =
            serde_json::from_value(json!({ "environments": ["custom"] })).unwrap_or_default();
        assert!(
            in_scope(&by_kind, &notice, &staging),
            "environments by kind"
        );
        // An alert names its environment only by id.
        let alert = Notice {
            environment: Some("env_prod".into()),
            ..failed()
        };
        let by_id: Scope =
            serde_json::from_value(json!({ "environments": ["env_prod"] })).unwrap_or_default();
        assert!(
            in_scope(&by_id, &alert, &Subject::default()),
            "environments by id"
        );
        let other_id: Scope =
            serde_json::from_value(json!({ "environments": ["env_staging"] })).unwrap_or_default();
        assert!(
            !in_scope(&other_id, &alert, &Subject::default()),
            "control: another environment's id"
        );
        let elsewhere: Scope =
            serde_json::from_value(json!({ "projects": ["prj_9"] })).unwrap_or_default();
        assert!(
            !in_scope(&elsewhere, &notice, &production()),
            "control: another project"
        );
    }

    #[test]
    fn actor_is_me_is_a_personal_rules_filter() {
        let mut notice = failed();
        notice.actor = Some("acc_me".into());
        let mine: Match =
            serde_json::from_value(json!({ "actor_is_me": true })).unwrap_or_default();
        assert!(matches(&mine, &notice, Some("acc_me")));
        assert!(!matches(&mine, &notice, Some("acc_other")));
        let others: Match =
            serde_json::from_value(json!({ "actor_is_me": false })).unwrap_or_default();
        assert!(!matches(&others, &notice, Some("acc_me")));
    }

    /// With no setting, or `+push`, a notice may go to the person's devices; `mute`,
    /// `in_app` and `in_app+email` keep it off them, and a muted project mutes them too.
    #[test]
    fn push_is_on_unless_a_setting_keeps_it_off() {
        let notice = failed();
        let with = |setting: &str| {
            let prefs = Preferences {
                per_event: [("deployments".to_owned(), setting.to_owned())].into(),
                ..Preferences::default()
            };
            allowed(&prefs, &notice)
        };
        assert!(allowed(&Preferences::default(), &notice).push);
        assert!(with("+push").push && with("+push").email && with("+push").in_app);
        for off in ["mute", "in_app", "in_app+email"] {
            assert!(!with(off).push, "{off}");
        }
        assert!(with("in_app+email").email, "control: email still goes");
        let muted = Preferences {
            muted_projects: vec!["prj_1".into()],
            ..Preferences::default()
        };
        assert!(!allowed(&muted, &notice).push);
    }

    #[test]
    fn preferences_narrow_what_reaches_a_person() {
        let notice = failed();
        let none = Preferences::default();
        assert!(allowed(&none, &notice).in_app && allowed(&none, &notice).email);
        let by_category = Preferences {
            per_event: [("deployments".to_owned(), "in_app".to_owned())].into(),
            ..Preferences::default()
        };
        let got = allowed(&by_category, &notice);
        assert!(got.in_app && !got.email);
        let event_wins = Preferences {
            per_event: [
                ("deployments".to_owned(), "mute".to_owned()),
                ("deployment.failed".to_owned(), "in_app+email".to_owned()),
            ]
            .into(),
            ..Preferences::default()
        };
        assert!(
            allowed(&event_wins, &notice).email,
            "the event's setting wins"
        );
        let muted = Preferences {
            muted_projects: vec!["prj_1".into()],
            ..Preferences::default()
        };
        let got = allowed(&muted, &notice);
        assert!(!got.in_app && !got.email);
        assert_eq!(notice.severity, Severity::Critical);
    }
}
