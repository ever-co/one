//! A-H23-2: the scoped evaluator against an independent reference model.
//!
//! The model is deliberately naive and shares no code with `bindings`: it lists every `(token,
//! object)` pair each grant source gives over a small, fully enumerated workspace, and answers
//! from that set. 10,000 random holders (roles, bindings of every kind and scope, conditions, API
//! key scopes) are compared on every token of every object, for [`decide`] and for [`reach`] (the
//! list filter must show exactly the objects `decide` allows).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "a test: a failed assertion is the failure"
)]

use std::collections::{BTreeMap, BTreeSet};

use ever_one_core::AccessScope;
use ever_one_tenancy::bindings::{
    Binding, Decision, Grant, GrantedBy, Holder, ScopeRef, Subject, anywhere, decide, granted_by,
    reach,
};
use ever_one_tenancy::conditions::{Clause, Condition, Op};
use ever_one_tenancy::levels::{Level, Preset};
use ever_one_tenancy::roles::{Catalog, HostingRights};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

// ── the workspace ───────────────────────────────────────────────────────────

/// Tokens and the level each is granted from, written out here (not read from the catalog).
const TOKENS: [(&str, u8); 11] = [
    ("apps:read", 0),
    ("logs:read", 1),
    ("apps:deploy", 2),
    ("backups:restore", 2),
    ("apps:write", 3),
    ("apps:exec", 3),
    ("apps:use", 3),
    ("apps:delete", 4),
    ("apps:manage", 5),
    ("audit:read", 1),
    ("billing:manage", 9),
];

#[derive(Debug, Clone)]
struct Obj {
    project: Option<&'static str>,
    environment: Option<&'static str>,
    resource: Option<&'static str>,
    target: Option<&'static str>,
    labels: BTreeMap<String, String>,
    project_labels: BTreeMap<String, String>,
    kind: Option<&'static str>,
    env_name: Option<&'static str>,
    env_protected: Option<bool>,
}

impl Obj {
    fn scope(&self) -> AccessScope {
        AccessScope {
            project: self.project.map(str::to_owned),
            environment: self.environment.map(str::to_owned),
            resource: self.resource.map(str::to_owned),
            target: self.target.map(str::to_owned),
            kind: self.kind.map(str::to_owned),
            labels: self.labels.clone(),
            project_labels: self.project_labels.clone(),
            env_kind: self.env_name.map(str::to_owned),
            env_name: self.env_name.map(str::to_owned),
            env_protected: self.env_protected,
            ..AccessScope::default()
        }
    }
}

fn labels(rng: &mut StdRng) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if rng.random_bool(0.6) {
        out.insert(
            "team".into(),
            ["payments", "web"][rng.random_range(0..2)].into(),
        );
    }
    if rng.random_bool(0.3) {
        out.insert("tier".into(), "prod".into());
    }
    out
}

/// Two projects; `p1` has a protected `production` and a `staging`, `p2` a `staging`; one
/// resource in each environment; one compute target.
fn workspace(rng: &mut StdRng) -> Vec<Obj> {
    let p1 = labels(rng);
    let p2 = labels(rng);
    let project = |id, l: &BTreeMap<String, String>| Obj {
        project: Some(id),
        environment: None,
        resource: None,
        target: None,
        labels: l.clone(),
        project_labels: l.clone(),
        kind: None,
        env_name: None,
        env_protected: None,
    };
    let env = |p, pl: &BTreeMap<String, String>, id, name, protected, rng: &mut StdRng| Obj {
        project: Some(p),
        environment: Some(id),
        resource: None,
        target: None,
        labels: labels(rng),
        project_labels: pl.clone(),
        kind: None,
        env_name: Some(name),
        env_protected: Some(protected),
    };
    let res = |e: &Obj, id, rng: &mut StdRng| Obj {
        resource: Some(id),
        labels: labels(rng),
        kind: Some(["app", "database"][rng.random_range(0..2)]),
        ..e.clone()
    };
    let e1 = env("p1", &p1, "e1", "production", true, rng);
    let e2 = env("p1", &p1, "e2", "staging", false, rng);
    let e3 = env("p2", &p2, "e3", "staging", false, rng);
    let r1 = res(&e1, "r1", rng);
    let r2 = res(&e2, "r2", rng);
    let r3 = res(&e3, "r3", rng);
    let target = Obj {
        project: None,
        environment: None,
        resource: None,
        target: Some("t1"),
        labels: BTreeMap::new(),
        project_labels: BTreeMap::new(),
        kind: None,
        env_name: None,
        env_protected: None,
    };
    vec![
        project("p1", &p1),
        project("p2", &p2),
        e1,
        e2,
        e3,
        r1,
        r2,
        r3,
        target,
    ]
}

fn catalog() -> Catalog {
    Catalog::new(["billing:manage", "billing:read"]).with_hosting([
        HostingRights {
            tokens: &[
                "apps:read",
                "apps:deploy",
                "apps:write",
                "apps:exec",
                "apps:use",
                "apps:delete",
                "apps:manage",
            ],
            sensitive_reads: &[],
            extra_verbs: &[],
        },
        HostingRights {
            tokens: &["logs:read"],
            sensitive_reads: &["logs:read"],
            extra_verbs: &[],
        },
        HostingRights {
            tokens: &["backups:restore"],
            sensitive_reads: &[],
            extra_verbs: &[("restore", "deploy")],
        },
    ])
}

// ── random holders ──────────────────────────────────────────────────────────

fn condition(rng: &mut StdRng) -> Option<Condition> {
    if rng.random_bool(0.6) {
        return None;
    }
    let clauses = (0..rng.random_range(1..=2))
        .map(|_| {
            let (attr, values): (&str, &[&str]) = match rng.random_range(0..5) {
                0 => ("labels.team", &["payments", "web"]),
                1 => ("project.labels.tier", &["prod"]),
                2 => ("env.name", &["production", "staging"]),
                3 => ("env.protected", &["true", "false"]),
                _ => ("kind", &["app", "database"]),
            };
            let op = [Op::In, Op::NotIn, Op::Exists][rng.random_range(0..3)];
            let values = if op == Op::Exists {
                Vec::new()
            } else {
                vec![values[rng.random_range(0..values.len())].to_owned()]
            };
            Clause {
                attr: attr.to_owned(),
                op,
                values,
            }
        })
        .collect();
    Some(Condition { all: clauses })
}

fn scope_ref(rng: &mut StdRng) -> ScopeRef {
    match rng.random_range(0..8) {
        0 => ScopeRef::Workspace,
        1 => ScopeRef::Project("p1".into()),
        2 => ScopeRef::Project("p2".into()),
        3 => ScopeRef::Environment {
            id: "e1".into(),
            project: "p1".into(),
        },
        4 => ScopeRef::Environment {
            id: "e3".into(),
            project: "p2".into(),
        },
        5 => ScopeRef::Resource {
            id: "r2".into(),
            environment: "e2".into(),
            project: "p1".into(),
        },
        6 => ScopeRef::Resource {
            id: "r1".into(),
            environment: "e1".into(),
            project: "p1".into(),
        },
        _ => ScopeRef::Target("t1".into()),
    }
}

fn subset(rng: &mut StdRng, of: &[&str], p: f64) -> BTreeSet<String> {
    of.iter()
        .filter(|_| rng.random_bool(p))
        .map(|t| (*t).to_owned())
        .collect()
}

fn grant(rng: &mut StdRng) -> Grant {
    let all: Vec<&str> = TOKENS.iter().map(|(t, _)| *t).collect();
    match rng.random_range(0..3) {
        0 => Grant::Preset(Preset::ALL[rng.random_range(0..Preset::ALL.len())]),
        1 => Grant::Level(Level::ALL[rng.random_range(0..Level::ALL.len())]),
        _ => Grant::CustomRole {
            name: "custom".into(),
            tokens: subset(rng, &all, 0.3),
        },
    }
}

// ── the reference model ─────────────────────────────────────────────────────

fn level_of(token: &str) -> Option<u8> {
    TOKENS
        .iter()
        .find(|(t, _)| *t == token)
        .map(|(_, l)| *l)
        .filter(|l| *l < 9)
}

fn verb(token: &str) -> &str {
    token.split(':').nth(1).unwrap()
}

fn holds(clause: &Clause, o: &Obj) -> bool {
    let label = clause.attr.starts_with("labels.") || clause.attr.starts_with("project.labels.");
    let value: Option<String> = if let Some(key) = clause.attr.strip_prefix("project.labels.") {
        o.project_labels.get(key).cloned()
    } else if let Some(key) = clause.attr.strip_prefix("labels.") {
        o.labels.get(key).cloned()
    } else {
        match clause.attr.as_str() {
            "kind" => o.kind.map(str::to_owned),
            "env.name" | "env.kind" => o.env_name.map(str::to_owned),
            "env.protected" => o
                .env_protected
                .map(|p| if p { "true" } else { "false" }.to_owned()),
            _ => unreachable!(),
        }
    };
    match (clause.op, value) {
        (Op::Exists, v) => v.is_some(),
        (Op::In, Some(v)) => clause.values.contains(&v),
        (Op::In, None) => false,
        (Op::NotIn, Some(v)) => !clause.values.contains(&v),
        (Op::NotIn, None) => label,
    }
}

fn within(scope: &ScopeRef, o: &Obj) -> bool {
    match scope {
        ScopeRef::Workspace => true,
        ScopeRef::Project(p) => o.project == Some(p.as_str()),
        ScopeRef::Environment { id, .. } => o.environment == Some(id.as_str()),
        ScopeRef::Resource { id, .. } => o.resource == Some(id.as_str()),
        ScopeRef::Target(t) => o.target == Some(t.as_str()),
    }
}

/// The objects a scope is strictly inside: an environment's project; a resource's environment
/// and project.
fn ancestors(scope: &ScopeRef, world: &[Obj]) -> Vec<usize> {
    let find = |p: &str, e: Option<&str>| {
        world
            .iter()
            .position(|o| o.project == Some(p) && o.environment == e && o.resource.is_none())
            .unwrap()
    };
    match scope {
        ScopeRef::Environment { project, .. } => vec![find(project, None)],
        ScopeRef::Resource {
            environment,
            project,
            ..
        } => vec![find(project, None), find(project, Some(environment))],
        _ => Vec::new(),
    }
}

fn preset_gives(preset: Preset, level: u8, verb: &str, o: &Obj) -> bool {
    match preset {
        Preset::Viewer => level == 0,
        Preset::Developer if o.env_protected == Some(true) => level <= 1,
        Preset::Developer | Preset::Operator => level <= 3,
        Preset::Deployer => level <= 2,
        Preset::Admin => true,
        Preset::AppOperator => level <= 3 && verb != "exec",
        Preset::AppUser => level == 0 || verb == "use",
    }
}

/// Every `(token, object)` the holder's role and bindings give.
fn triples(
    role: &BTreeSet<String>,
    bindings: &[Binding],
    world: &[Obj],
) -> BTreeSet<(String, usize)> {
    let mut out = BTreeSet::new();
    for (i, _) in world.iter().enumerate() {
        for token in role {
            out.insert((token.clone(), i));
        }
    }
    for b in bindings {
        for (i, o) in world.iter().enumerate() {
            if !within(&b.scope, o) {
                continue;
            }
            if let Some(c) = &b.condition
                && !c.all.iter().all(|clause| holds(clause, o))
            {
                continue;
            }
            for (token, _) in TOKENS {
                let Some(level) = level_of(token) else {
                    continue;
                };
                let gives = match &b.grant {
                    Grant::Preset(p) => preset_gives(*p, level, verb(token), o),
                    Grant::Level(l) => level <= rank(*l),
                    Grant::CustomRole { tokens, .. } => tokens.contains(token),
                };
                if gives {
                    out.insert((token.to_owned(), i));
                }
            }
        }
        for i in ancestors(&b.scope, world) {
            for (token, _) in TOKENS {
                if level_of(token) == Some(0) {
                    out.insert((token.to_owned(), i));
                }
            }
        }
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Allow,
    Forbidden,
    NotFound,
}

fn model(
    granted: &BTreeSet<(String, usize)>,
    bound: &BTreeSet<(String, usize)>,
    role: &BTreeSet<String>,
    keys: &[String],
    token: &str,
    object: usize,
) -> Answer {
    if granted.contains(&(token.to_owned(), object)) {
        if keys.is_empty() || keys.iter().any(|k| k == token) {
            return Answer::Allow;
        }
        return Answer::Forbidden;
    }
    // Visible: the role holds anything of the token's plugin, or a binding gives a read of the
    // object.
    let prefix = token.split(':').next().unwrap();
    let member_of_plugin = role.iter().any(|t| t.split(':').next() == Some(prefix));
    let reads_object = TOKENS
        .iter()
        .any(|(t, l)| *l < 9 && verb(t) == "read" && bound.contains(&((*t).to_owned(), object)));
    if member_of_plugin || reads_object {
        Answer::Forbidden
    } else {
        Answer::NotFound
    }
}

const fn rank(level: Level) -> u8 {
    match level {
        Level::View => 0,
        Level::ViewSensitive => 1,
        Level::Deploy => 2,
        Level::Write => 3,
        Level::Delete => 4,
        Level::Admin => 5,
    }
}

// ── the comparison ──────────────────────────────────────────────────────────

#[test]
fn the_evaluator_agrees_with_the_reference_model() {
    let catalog = catalog();
    let all: Vec<&str> = TOKENS.iter().map(|(t, _)| *t).collect();
    let mut rng = StdRng::seed_from_u64(0x4823);
    let mut decisions = 0_usize;
    let mut allowed = 0_usize;
    for case in 0..10_000 {
        let world = workspace(&mut rng);
        let role: BTreeSet<String> = match rng.random_range(0..5) {
            0 => catalog.grants_of("guest"),
            1 => catalog.grants_of("viewer"),
            2 => catalog.grants_of("member"),
            3 => subset(&mut rng, &all, 0.2),
            _ => BTreeSet::new(),
        };
        let bindings: Vec<Binding> = (0..rng.random_range(0..=4))
            .map(|n| Binding {
                id: format!("rb_{n}"),
                subject: Subject::Account("acc".into()),
                grant: grant(&mut rng),
                scope: scope_ref(&mut rng),
                condition: condition(&mut rng),
            })
            .collect();
        let keys: Vec<String> = if rng.random_bool(0.2) {
            subset(&mut rng, &all, 0.5).into_iter().collect()
        } else {
            Vec::new()
        };
        let holder = Holder {
            role: &role,
            bindings: &bindings,
            key_scopes: &keys,
        };
        let expected = triples(&role, &bindings, &world);
        let bound = triples(&BTreeSet::new(), &bindings, &world);
        for token in all.iter().copied() {
            let filter = reach(&catalog, &holder, token);
            // What a list or an object action asks first.
            let somewhere = anywhere(&catalog, &holder, token);
            for (i, o) in world.iter().enumerate() {
                let scope = o.scope();
                let want = model(&expected, &bound, &role, &keys, token, i);
                let got = match decide(&catalog, &holder, token, &scope) {
                    Decision::Allow => Answer::Allow,
                    Decision::Forbidden(_) => Answer::Forbidden,
                    Decision::NotFound => Answer::NotFound,
                };
                assert_eq!(
                    got, want,
                    "case {case}: `{token}` on {o:?}\nrole {role:?}\nbindings {bindings:#?}\nkeys {keys:?}"
                );
                // `access.check` names a grant exactly where the account, without a key, is allowed.
                let unkeyed = Holder {
                    key_scopes: &[],
                    ..holder
                };
                assert_eq!(
                    granted_by(&catalog, &role, &bindings, token, &scope).is_some(),
                    decide(&catalog, &unkeyed, token, &scope) == Decision::Allow,
                    "case {case}: what grants `{token}` on {o:?}\nrole {role:?}\nbindings \
                     {bindings:#?}"
                );
                assert_eq!(
                    filter.matches(&scope),
                    want == Answer::Allow,
                    "case {case}: the list filter for `{token}` on {o:?}: {filter:?}\nbindings {bindings:#?}"
                );
                if want == Answer::Allow {
                    assert_eq!(
                        somewhere,
                        Decision::Allow,
                        "case {case}: `{token}` is allowed on {o:?} but not anywhere"
                    );
                }
                if somewhere == Decision::NotFound {
                    assert_eq!(
                        got,
                        Answer::NotFound,
                        "case {case}: `{token}` is not found anywhere but answers on {o:?}\nrole \
                         {role:?}\nbindings {bindings:#?}\nkeys {keys:?}"
                    );
                }
                decisions += 1;
                allowed += usize::from(want == Answer::Allow);
            }
        }
    }
    // Known-good control: the cases exercise both answers in quantity.
    assert!(
        allowed > decisions / 10 && allowed < decisions * 9 / 10,
        "{allowed} of {decisions}"
    );
}

/// Scenario 1, the M3 demo, as a fixed vector: Dana is a `guest` with a `developer` binding on
/// project `shop`.
#[test]
fn a_developer_deploys_staging_not_production() {
    let catalog = catalog();
    let role = catalog.grants_of("guest");
    let bindings = [Binding {
        id: "rb_dana".into(),
        subject: Subject::Account("dana".into()),
        grant: Grant::Preset(Preset::Developer),
        scope: ScopeRef::Project("shop".into()),
        condition: None,
    }];
    let holder = Holder {
        role: &role,
        bindings: &bindings,
        key_scopes: &[],
    };
    let env = |name: &str, protected| AccessScope {
        project: Some("shop".into()),
        project_slug: Some("shop".into()),
        environment: Some(format!("env_{name}")),
        env_name: Some(name.into()),
        env_protected: Some(protected),
        ..AccessScope::default()
    };
    let (staging, production) = (env("staging", false), env("production", true));
    assert_eq!(
        decide(&catalog, &holder, "apps:deploy", &staging),
        Decision::Allow
    );
    assert_eq!(
        decide(&catalog, &holder, "apps:deploy", &production),
        Decision::Forbidden("needs `apps:deploy` on environment `production` of `shop`".into())
    );
    assert_eq!(
        decide(&catalog, &holder, "logs:read", &production),
        Decision::Allow,
        "she reads its logs"
    );
    // `access.check` names the binding that allows it, and none where it is refused.
    assert_eq!(
        granted_by(&catalog, &role, &bindings, "apps:deploy", &staging),
        Some(GrantedBy::Binding(&bindings[0]))
    );
    assert_eq!(
        granted_by(&catalog, &role, &bindings, "apps:deploy", &production),
        None
    );
    let elsewhere = AccessScope::project("other");
    assert_eq!(
        decide(&catalog, &holder, "apps:read", &elsewhere),
        Decision::NotFound
    );
    assert_eq!(
        decide(&catalog, &holder, "billing:manage", &staging),
        Decision::Forbidden("your role does not include `billing:manage`".into()),
        "a workspace-level token is never a binding's; she sees the environment, so 403"
    );
}
