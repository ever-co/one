//! Validation (spec 028 / H07 decision 7): is the cluster's version in the supported window, and
//! does the credential hold exactly what [`crate::rbac`] publishes?
//!
//! The credential's rules are read with one `SelfSubjectRulesReview` per namespace Ever One
//! works in (`ever-one-system`, or each namespace a person prepared); every permission the rules
//! do not show is asked again with a `SelfSubjectAccessReview`, which also covers authorizers
//! the rules review cannot describe. A permission is reported missing only when both say no.
//! An optional rule (an add-on's API group) is asked for only when the cluster serves the group.
//!
//! The `NetworkPolicy` enforcement probe needs pods; it runs with the cluster sandbox's adapter
//! (`network_policy_enforced` stays unproven, so false, until then).

use ever_one_k8s_apply::{Body, Client, KubeError};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::discover::version_of;
use crate::rbac::{self, CLUSTER_ROLE, Needed, SYSTEM_NAMESPACE, Scope};

/// The supported versions (Q-H07-6: the newest four minors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    /// The oldest minor accepted.
    pub(crate) oldest: u32,
    /// The newest minor tested; newer ones are accepted with a warning.
    pub(crate) newest: u32,
}

/// One rule a review answered.
#[derive(Debug, Clone, Default, Deserialize)]
struct ReviewedRule {
    #[serde(default)]
    verbs: Vec<String>,
    #[serde(default, rename = "apiGroups")]
    api_groups: Vec<String>,
    #[serde(default)]
    resources: Vec<String>,
    #[serde(default, rename = "resourceNames")]
    resource_names: Vec<String>,
}

impl ReviewedRule {
    fn covers(&self, need: &Needed) -> bool {
        let any = |list: &[String], value: &str| list.iter().any(|v| v == "*" || v == value);
        let resource = self.resources.iter().any(|r| {
            r == "*"
                || r == need.resource
                || need
                    .resource
                    .split_once('/')
                    .is_some_and(|(base, _)| r == &format!("{base}/*"))
        });
        any(&self.verbs, need.verb)
            && any(&self.api_groups, need.group)
            && resource
            && (self.resource_names.is_empty()
                || need
                    .name
                    .is_some_and(|n| self.resource_names.iter().any(|r| r == n)))
    }

    fn is_everything(&self) -> bool {
        [&self.verbs, &self.api_groups, &self.resources]
            .iter()
            .all(|list| list.iter().any(|v| v == "*"))
    }
}

/// What validation found.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct Report {
    /// The cluster's version.
    pub(crate) version: String,
    /// In the supported window.
    pub(crate) version_supported: bool,
    /// Each missing permission, as `verb resource[.group]` with the role that grants it.
    pub(crate) missing: Vec<Missing>,
    /// The credential holds every permission of every resource (cluster-admin).
    pub(crate) broader_than_needed: bool,
    /// Pod Security Admission is built in from Kubernetes 1.25.
    pub(crate) pod_security_admission: bool,
    /// Whether `NetworkPolicy` is enforced, as a probe showed; `None` until a probe ran.
    pub(crate) network_policy_enforced: Option<bool>,
    /// What a person should know (a version newer than tested, an access review that could not
    /// be asked).
    pub(crate) warnings: Vec<String>,
    /// The scope validated (`cluster` or `namespaces`).
    pub(crate) scope: String,
}

/// One missing permission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Missing {
    /// `verb resource[.group]`.
    pub(crate) permission: String,
    /// The role of the published RBAC that grants it.
    pub(crate) role: String,
    /// The namespace it was checked in (empty: cluster-wide).
    pub(crate) namespace: String,
}

impl Report {
    /// Whether Ever One can use the cluster: a supported version and nothing missing.
    pub(crate) fn passes(&self) -> bool {
        self.version_supported && self.missing.is_empty()
    }

    /// One sentence for a person (a program's "needs a human" reason).
    pub(crate) fn summary(&self) -> String {
        if !self.version_supported {
            return format!("Kubernetes {} is not supported", self.version);
        }
        if self.missing.is_empty() {
            return "the cluster holds every permission Ever One needs".to_owned();
        }
        let first: Vec<&str> = self
            .missing
            .iter()
            .take(3)
            .map(|m| m.permission.as_str())
            .collect();
        format!(
            "{} permission(s) are missing ({}{}); apply the RBAC from `kubernetes.rbac`, then validate again",
            self.missing.len(),
            first.join(", "),
            if self.missing.len() > 3 { ", …" } else { "" }
        )
    }
}

async fn rules_review(
    client: &Client,
    namespace: &str,
) -> Result<(Vec<ReviewedRule>, bool), KubeError> {
    let review = json!({
        "apiVersion": "authorization.k8s.io/v1",
        "kind": "SelfSubjectRulesReview",
        "spec": { "namespace": namespace },
    });
    let answer = client
        .call(
            Method::POST,
            "/apis/authorization.k8s.io/v1/selfsubjectrulesreviews",
            Body::Json(&review),
        )
        .await?;
    if !answer.status.is_success() {
        // A credential that may not even review its own rules: every permission is asked
        // one by one instead.
        return Ok((Vec::new(), true));
    }
    let body = answer.json();
    let rules = body["status"]["resourceRules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| serde_json::from_value(r.clone()).ok())
        .collect();
    Ok((rules, body["status"]["incomplete"] == true))
}

async fn access_review(
    client: &Client,
    need: &Needed,
    namespace: &str,
) -> Result<Option<bool>, KubeError> {
    let (resource, subresource) = need
        .resource
        .split_once('/')
        .map_or((need.resource, ""), |(r, s)| (r, s));
    let mut attributes = json!({
        "verb": need.verb,
        "group": need.group,
        "resource": resource,
    });
    if !subresource.is_empty() {
        attributes["subresource"] = json!(subresource);
    }
    if !namespace.is_empty() {
        attributes["namespace"] = json!(namespace);
    }
    if let Some(name) = need.name {
        attributes["name"] = json!(name);
    }
    let review = json!({
        "apiVersion": "authorization.k8s.io/v1",
        "kind": "SelfSubjectAccessReview",
        "spec": { "resourceAttributes": attributes },
    });
    let answer = client
        .call(
            Method::POST,
            "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews",
            Body::Json(&review),
        )
        .await?;
    if !answer.status.is_success() {
        return Ok(None);
    }
    Ok(answer.json()["status"]["allowed"].as_bool())
}

/// Validates the credential behind `client`. `groups` are the API groups the cluster serves
/// (optional rules are asked for only when their group is among them); `namespaces` are the
/// prepared namespaces of a `namespaces` scope.
///
/// # Errors
/// The API server was not reached, or refused `/version`.
pub(crate) async fn validate(
    client: &Client,
    window: Window,
    scope: Scope,
    namespaces: &[String],
    groups: &[String],
) -> Result<Report, KubeError> {
    let version = client.get("/version").await?.unwrap_or(Value::Null);
    let (version, minor) = version_of(&version).unwrap_or_default();
    let mut report = Report {
        version_supported: minor >= window.oldest,
        pod_security_admission: minor >= 25,
        scope: scope.as_str().to_owned(),
        ..Report::default()
    };
    if minor > window.newest {
        report.warnings.push(format!(
            "Kubernetes {version} is newer than the newest version tested (1.{})",
            window.newest
        ));
    }
    report.version = version;

    let places: Vec<String> = match scope {
        Scope::Cluster => vec![SYSTEM_NAMESPACE.to_owned()],
        Scope::Namespaces => namespaces.to_vec(),
    };
    let needed: Vec<Needed> = rbac::required(scope)
        .into_iter()
        .filter(|n| !n.optional || groups.iter().any(|g| g == n.asked_with.unwrap_or(n.group)))
        .collect();
    for place in &places {
        let (rules, incomplete) = rules_review(client, place).await?;
        if rules.iter().any(ReviewedRule::is_everything) {
            report.broader_than_needed = true;
        }
        for need in &needed {
            // Cluster-wide rules are checked once, in the first place.
            let cluster_wide = need.role == CLUSTER_ROLE;
            if cluster_wide && place != &places[0] {
                continue;
            }
            if rules.iter().any(|r| r.covers(need)) {
                continue;
            }
            let namespace = if cluster_wide { "" } else { place.as_str() };
            match access_review(client, need, namespace).await? {
                Some(true) => {}
                Some(false) => report.missing.push(Missing {
                    permission: need.label(),
                    role: need.role.to_owned(),
                    namespace: namespace.to_owned(),
                }),
                None => {
                    report.warnings.push(format!(
                        "could not ask whether `{}` is allowed{}",
                        need.label(),
                        if incomplete {
                            " (the rules review is incomplete)"
                        } else {
                            ""
                        }
                    ));
                    report.missing.push(Missing {
                        permission: need.label(),
                        role: need.role.to_owned(),
                        namespace: namespace.to_owned(),
                    });
                }
            }
        }
    }
    report
        .missing
        .sort_by(|a, b| a.permission.cmp(&b.permission));
    report.missing.dedup();
    Ok(report)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use ever_one_k8s_apply::Client;
    use ever_one_k8s_apply::testing::{FakeApiServer, Recorded};
    use reqwest::StatusCode;
    use serde_json::{Value, json};

    use super::{Window, validate};
    use crate::rbac::{RULES, Role, Scope};

    const WINDOW: Window = Window {
        oldest: 34,
        newest: 37,
    };

    /// The rules the published RBAC grants, as a rules review would list them, minus `drop`
    /// (`(verb, resource)` pairs).
    pub(crate) fn published_rules(drop: &[(&str, &str)]) -> Vec<Value> {
        let mut out = Vec::new();
        for rule in RULES {
            for resource in rule.resources {
                let verbs: Vec<&str> = rule
                    .verbs
                    .iter()
                    .copied()
                    .filter(|v| !drop.contains(&(*v, *resource)))
                    .collect();
                if verbs.is_empty() {
                    continue;
                }
                let mut r =
                    json!({ "verbs": verbs, "apiGroups": [rule.group], "resources": [resource] });
                if !rule.names.is_empty() {
                    r["resourceNames"] = json!(rule.names);
                }
                out.push(r);
            }
        }
        out
    }

    /// A cluster at `version` whose credential holds `rules`, and whose access reviews say no to
    /// whatever the rules do not show.
    pub(crate) fn cluster(
        version: &str,
        rules: Vec<Value>,
    ) -> impl Fn(&Recorded) -> Option<(StatusCode, Value)> + Send + Sync + 'static {
        let version = version.to_owned();
        move |call: &Recorded| match call.path.as_str() {
            "/version" => Some((
                StatusCode::OK,
                json!({ "gitVersion": format!("v{version}") }),
            )),
            "/apis/authorization.k8s.io/v1/selfsubjectrulesreviews" => Some((
                StatusCode::CREATED,
                json!({ "status": { "resourceRules": rules, "incomplete": false } }),
            )),
            "/apis/authorization.k8s.io/v1/selfsubjectaccessreviews" => Some((
                StatusCode::CREATED,
                json!({ "status": { "allowed": false } }),
            )),
            _ => None,
        }
    }

    async fn run(fake: &FakeApiServer, scope: Scope, groups: &[&str]) -> super::Report {
        let client = Client::new(reqwest::Client::new(), fake.serve().await, "t");
        let groups: Vec<String> = groups.iter().map(|g| (*g).to_owned()).collect();
        validate(&client, WINDOW, scope, &["shop-prod".to_owned()], &groups)
            .await
            .unwrap()
    }

    /// A-H07-7: exactly the missing verbs are listed (a credential lacking `pods/exec` and
    /// `patch networkpolicies`), with the full published RBAC as the control.
    #[tokio::test]
    async fn validation_lists_exactly_the_missing_verbs() {
        let fake = FakeApiServer::new();
        fake.answer_with(cluster("1.36.4", published_rules(&[])));
        let full = run(&fake, Scope::Cluster, &[]).await;
        assert!(full.passes(), "{full:?}");
        assert!(full.missing.is_empty() && !full.broader_than_needed);
        assert_eq!(full.version, "1.36.4");
        assert!(full.version_supported && full.pod_security_admission);
        assert!(
            fake.take()
                .iter()
                .all(|c| !c.path.ends_with("selfsubjectaccessreviews")),
            "nothing is asked twice when the rules review shows it"
        );

        let fake = FakeApiServer::new();
        fake.answer_with(cluster(
            "1.36.4",
            published_rules(&[
                ("create", "pods/exec"),
                ("get", "pods/exec"),
                ("patch", "networkpolicies"),
            ]),
        ));
        let lacking = run(&fake, Scope::Cluster, &[]).await;
        let missing: Vec<&str> = lacking
            .missing
            .iter()
            .map(|m| m.permission.as_str())
            .collect();
        assert_eq!(
            missing,
            [
                "create pods/exec",
                "get pods/exec",
                "patch networkpolicies.networking.k8s.io"
            ]
        );
        assert!(
            lacking
                .missing
                .iter()
                .all(|m| m.role == "ever-one-workloads" && m.namespace == "ever-one-system")
        );
        assert!(!lacking.passes());
        assert!(lacking.summary().contains("3 permission(s) are missing"));
    }

    #[tokio::test]
    async fn optional_rules_are_asked_only_when_the_cluster_serves_their_group() {
        let base_only: Vec<Value> = published_rules(&[])
            .into_iter()
            .filter(|r| {
                !r["apiGroups"][0]
                    .as_str()
                    .unwrap_or_default()
                    .contains("cert-manager")
            })
            .collect();
        let fake = FakeApiServer::new();
        fake.answer_with(cluster("1.36.4", base_only.clone()));
        assert!(
            run(&fake, Scope::Cluster, &[]).await.passes(),
            "no cert-manager: nothing to ask"
        );
        let fake = FakeApiServer::new();
        fake.answer_with(cluster("1.36.4", base_only));
        let with = run(&fake, Scope::Cluster, &["cert-manager.io"]).await;
        assert!(!with.passes());
        assert!(
            with.missing
                .iter()
                .all(|m| m.permission.contains("cert-manager.io")),
            "{:?}",
            with.missing
        );
    }

    #[tokio::test]
    async fn cluster_admin_passes_and_is_called_broader_than_needed() {
        let fake = FakeApiServer::new();
        fake.answer_with(cluster(
            "1.35.1",
            vec![json!({ "verbs": ["*"], "apiGroups": ["*"], "resources": ["*"] })],
        ));
        let report = run(
            &fake,
            Scope::Cluster,
            &["cert-manager.io", "postgresql.cnpg.io"],
        )
        .await;
        assert!(report.passes() && report.broader_than_needed, "{report:?}");
    }

    #[tokio::test]
    async fn versions_outside_the_window() {
        let fake = FakeApiServer::new();
        fake.answer_with(cluster("1.31.9", published_rules(&[])));
        let old = run(&fake, Scope::Cluster, &[]).await;
        assert!(!old.version_supported && !old.passes());
        assert_eq!(old.summary(), "Kubernetes 1.31.9 is not supported");
        let fake = FakeApiServer::new();
        fake.answer_with(cluster("1.38.0", published_rules(&[])));
        let new = run(&fake, Scope::Cluster, &[]).await;
        assert!(new.passes(), "a newer version is accepted");
        assert_eq!(new.warnings.len(), 1);
    }

    #[tokio::test]
    async fn the_namespaces_scope_checks_each_prepared_namespace_and_no_cluster_rule() {
        let workloads: Vec<Value> = published_rules(&[])
            .into_iter()
            .filter(|r| {
                let resource = r["resources"][0].as_str().unwrap_or_default();
                RULES
                    .iter()
                    .any(|rule| rule.role == Role::Workloads && rule.resources.contains(&resource))
            })
            .collect();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let fake = FakeApiServer::new();
        let answer = cluster("1.36.4", workloads);
        let record = Arc::clone(&seen);
        fake.answer_with(move |call| {
            if call.path.ends_with("selfsubjectrulesreviews") {
                record
                    .lock()
                    .unwrap()
                    .push(call.json()["spec"]["namespace"].clone());
            }
            answer(call)
        });
        let report = run(&fake, Scope::Namespaces, &[]).await;
        assert!(report.passes(), "{report:?}");
        assert_eq!(*seen.lock().unwrap(), [json!("shop-prod")]);
    }
}
