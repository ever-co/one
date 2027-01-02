//! Spec 089 / H68 decision 12 and A-H68-6 on a cluster: a helper only its app reaches. The
//! policies of one namespace (the namespace's own two and each workload's) go through a small
//! evaluator of `NetworkPolicy` that follows Kubernetes: a pod some policy selects for a direction
//! is isolated in it, and a connection passes when the source's egress and the destination's
//! ingress both let it.

use std::collections::BTreeMap;

use ever_one_deploy_api::workload::Workload;
use serde_json::{Value, json};

use crate::names::label;
use crate::policy;
use crate::standard::{Context, Owner, reach_policy, render};

const NS: &str = "ever-prj-1-env-1";
const ROUTES: &str = "ingress-nginx";
const ALLOWED: &str = "10.20.0.0/16";

/// A pod: its namespace and labels.
#[derive(Debug)]
struct Pod {
    namespace: String,
    labels: BTreeMap<String, String>,
}

fn matches(selector: &Value, labels: &BTreeMap<String, String>) -> bool {
    let by_label = selector["matchLabels"].as_object().is_none_or(|m| {
        m.iter()
            .all(|(k, v)| labels.get(k).map(String::as_str) == v.as_str())
    });
    let by_expression = selector["matchExpressions"].as_array().is_none_or(|all| {
        all.iter().all(|e| {
            let key = e["key"].as_str().unwrap();
            let values: Vec<&str> = e["values"]
                .as_array()
                .map(|v| v.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            match e["operator"].as_str().unwrap() {
                "Exists" => labels.contains_key(key),
                "DoesNotExist" => !labels.contains_key(key),
                "In" => labels
                    .get(key)
                    .is_some_and(|v| values.contains(&v.as_str())),
                "NotIn" => labels
                    .get(key)
                    .is_none_or(|v| !values.contains(&v.as_str())),
                other => panic!("operator {other}"),
            }
        })
    });
    by_label && by_expression
}

/// Whether `peer` of a policy in `namespace` names `pod` (an `ipBlock` never names a pod here:
/// the internet rule cuts every private range out, and pods have private addresses).
fn peer_names(peer: &Value, namespace: &str, pod: &Pod) -> bool {
    if peer.get("ipBlock").is_some() {
        return false;
    }
    let in_namespace = match peer.get("namespaceSelector") {
        Some(selector) => matches(
            selector,
            &BTreeMap::from([(
                "kubernetes.io/metadata.name".to_owned(),
                pod.namespace.clone(),
            )]),
        ),
        None => pod.namespace == namespace,
    };
    in_namespace
        && peer
            .get("podSelector")
            .is_none_or(|selector| matches(selector, &pod.labels))
}

/// Whether the policies of `pod`'s namespace let `other` through in `direction` (`Ingress`:
/// `other` calls `pod`; `Egress`: `pod` calls `other`).
fn lets(policies: &[Value], direction: &str, pod: &Pod, other: &Pod) -> bool {
    let (rules, peers) = if direction == "Ingress" {
        ("ingress", "from")
    } else {
        ("egress", "to")
    };
    let selecting: Vec<&Value> = policies
        .iter()
        .filter(|p| p["metadata"]["namespace"] == pod.namespace.as_str())
        .filter(|p| {
            p["spec"]["policyTypes"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t == direction))
        })
        .filter(|p| matches(&p["spec"]["podSelector"], &pod.labels))
        .collect();
    if selecting.is_empty() {
        return true;
    }
    selecting.iter().any(|p| {
        p["spec"][rules].as_array().is_some_and(|rules| {
            rules.iter().any(|rule| {
                rule.get(peers).and_then(Value::as_array).is_none_or(|all| {
                    all.iter()
                        .any(|peer| peer_names(peer, &pod.namespace, other))
                })
            })
        })
    })
}

fn reaches(policies: &[Value], from: &Pod, to: &Pod) -> bool {
    lets(policies, "Egress", from, to) && lets(policies, "Ingress", to, from)
}

fn context(resource: &str) -> Context {
    let mut cx = Context::new(
        NS,
        Owner {
            workspace: "ws_1".into(),
            project: "prj_1".into(),
            environment: "env_1".into(),
            resource: resource.into(),
            instance: None,
        },
    );
    cx.egress_allow = vec![ALLOWED.to_owned()];
    cx
}

/// The shop of A-H68-6: a web process, a worker and a search helper, the last two the app's
/// alone (as the works-app format declares them); the blog: one web process.
fn shop() -> Workload {
    let image = json!({ "registry": "ghcr.io", "repository": "acme/shop",
                        "digest": format!("sha256:{}", "c".repeat(64)) });
    serde_json::from_value(json!({ "processes": [
        { "name": "web", "image": image, "ports": [{ "name": "http", "port": 3000 }] },
        { "name": "worker", "image": image, "reach": "app" },
        { "name": "search", "image": image, "ports": [{ "name": "http", "port": 7700 }],
          "reach": "app" },
    ] }))
    .unwrap()
}

fn blog() -> Workload {
    serde_json::from_value(json!({ "processes": [
        { "name": "web",
          "image": { "registry": "ghcr.io", "repository": "acme/blog",
                     "digest": format!("sha256:{}", "d".repeat(64)) },
          "ports": [{ "name": "http", "port": 8080 }] },
    ] }))
    .unwrap()
}

/// The namespace's own policies, as every apply writes them.
fn namespace_policies() -> Vec<Value> {
    policy::network_policies(NS, &[ROUTES.to_owned()], &[ALLOWED.to_owned()]).to_vec()
}

/// A pod without labels in `namespace`.
fn pod_in(namespace: &str) -> Pod {
    Pod {
        namespace: namespace.to_owned(),
        labels: BTreeMap::new(),
    }
}

/// The pods of one rendered workload by process, and its network policies.
fn rendered(workload: &Workload, cx: &Context) -> (BTreeMap<String, Pod>, Vec<Value>) {
    let set = render(workload, cx).unwrap();
    let pods = set
        .of_kind("Deployment")
        .map(|d| {
            let labels: BTreeMap<String, String> =
                serde_json::from_value(d.body["spec"]["template"]["metadata"]["labels"].clone())
                    .unwrap();
            (
                labels[label::PROCESS].clone(),
                Pod {
                    namespace: NS.to_owned(),
                    labels,
                },
            )
        })
        .collect();
    let policies = set
        .of_kind("NetworkPolicy")
        .map(|p| p.body.clone())
        .collect();
    (pods, policies)
}

#[test]
fn a_helper_is_reached_by_its_app_alone() {
    let (shop_pods, shop_policies) = rendered(&shop(), &context("res_shop"));
    let (blog_pods, blog_policies) = rendered(&blog(), &context("res_blog"));
    assert_eq!(shop_policies.len(), 1, "the shop's own policy");
    assert!(
        blog_policies.is_empty(),
        "a workload without a helper has none"
    );
    assert!(
        !blog_pods
            .values()
            .any(|p| p.labels.contains_key(label::REACH)),
        "nor a reach label"
    );
    let mut policies = namespace_policies();
    policies.extend(shop_policies);
    let routes = pod_in(ROUTES);
    let (web, worker, search) = (
        &shop_pods["web"],
        &shop_pods["worker"],
        &shop_pods["search"],
    );
    let other = &blog_pods["web"];
    assert_eq!(search.labels[label::REACH], "app");
    assert!(!web.labels.contains_key(label::REACH));

    // The app reaches its helpers, and they reach each other.
    assert!(reaches(&policies, web, search));
    assert!(reaches(&policies, web, worker));
    assert!(reaches(&policies, worker, search));
    // Another app of the same environment does not, nor does the route controller.
    assert!(!reaches(&policies, other, search));
    assert!(!reaches(&policies, other, worker));
    assert!(!reaches(&policies, &routes, search));
    // The controls: everything else is as before. The other app and the route controller
    // reach the app's web process, the apps reach each other's, and a helper calls out into
    // its namespace as every pod does.
    assert!(reaches(&policies, other, web));
    assert!(reaches(&policies, web, other));
    assert!(reaches(&policies, &routes, web));
    assert!(reaches(&policies, &routes, other));
    assert!(reaches(&policies, search, other));
}

/// A pod that held `reach` outlives its workload's own policy: that one is pruned as soon as an
/// apply renders none, while the old pod serves until its replacement is ready, or until it has
/// ended. The namespace's policy for such pods still holds it: no other app, no route controller
/// and no other namespace gets in, and it gets out to no other namespace. Control: with the
/// namespace's default policy alone, every one of these passes.
#[test]
fn a_helper_left_behind_is_never_open() {
    let (before, own) = rendered(&shop(), &context("res_shop"));
    let (blog_pods, blog_policies) = rendered(&blog(), &context("res_blog"));
    assert_eq!(own.len(), 1);
    assert!(blog_policies.is_empty());
    let routes = pod_in(ROUTES);
    let elsewhere = pod_in("ever-prj-2-env-1");

    // The app as its last helper loses `reach`, and as its helpers are removed.
    let mut without_reach = shop();
    for process in &mut without_reach.processes {
        process.reach = None;
    }
    let mut without_helpers = shop();
    without_helpers.processes.retain(|p| p.reach.is_none());
    assert_eq!(without_helpers.processes.len(), 1);
    let after = |workload: &Workload| rendered(workload, &context("res_shop")).1;
    for (scenario, left) in [
        ("reach removed from the last helper", after(&without_reach)),
        ("the helpers removed", after(&without_helpers)),
        ("the app removed", Vec::new()),
    ] {
        assert!(left.is_empty(), "{scenario}: the workload has no policy");
        let mut policies = namespace_policies();
        policies.extend(left);
        for helper in [&before["search"], &before["worker"]] {
            for other in [&blog_pods["web"], &routes, &elsewhere] {
                assert!(
                    !reaches(&policies, other, helper),
                    "{scenario}: {other:?} reaches {helper:?}"
                );
            }
            assert!(
                !reaches(&policies, helper, &elsewhere),
                "{scenario}: {helper:?} reaches another namespace"
            );
            // It calls out into its own namespace as every pod does.
            assert!(reaches(&policies, helper, &blog_pods["web"]), "{scenario}");

            let default = [policy::network_policy(
                NS,
                &[ROUTES.to_owned()],
                &[ALLOWED.to_owned()],
            )];
            for other in [&blog_pods["web"], &routes, &elsewhere] {
                assert!(reaches(&default, other, helper), "the control: {other:?}");
            }
            assert!(reaches(&default, helper, &elsewhere), "the control");
        }
    }
}

/// A namespace without helpers has the policy too, and it changes nothing for the pods there.
#[test]
fn a_namespace_without_helpers_keeps_its_pods_as_they_were() {
    let (blog_pods, blog_policies) = rendered(&blog(), &context("res_blog"));
    assert!(blog_policies.is_empty());
    let policies = namespace_policies();
    let reach = policies
        .iter()
        .find(|p| p["metadata"]["name"] == policy::REACH_NETWORK_POLICY)
        .expect("the policy is there without a helper");
    let web = &blog_pods["web"];
    assert!(!matches(&reach["spec"]["podSelector"], &web.labels));
    assert!(reaches(&policies, &pod_in(ROUTES), web));
    assert!(reaches(&policies, &pod_in(NS), web));
    assert!(!reaches(&policies, &pod_in("ever-prj-2-env-1"), web));
}

/// A helper's own policy lets it out exactly as the namespace's policy lets every pod out, and
/// lets in the pods of its workload alone (of a per-ref instance, the instance's own).
#[test]
fn a_helpers_policy_lets_it_out_as_the_namespace_does() {
    let mut cx = context("res_shop");
    let own = reach_policy(&cx);
    let namespace = policy::network_policy(NS, &[ROUTES.to_owned()], &[ALLOWED.to_owned()]);
    assert_eq!(own["spec"]["egress"], namespace["spec"]["egress"]);
    assert_eq!(
        own["spec"]["ingress"],
        json!([{ "from": [{ "podSelector": { "matchLabels": {
            label::RESOURCE: "res_shop"
        } } }] }])
    );
    cx.owner.instance = Some("pr-7".into());
    let preview = reach_policy(&cx);
    assert_eq!(
        preview["spec"]["podSelector"]["matchLabels"][label::REF],
        "pr-7"
    );
    assert_eq!(
        preview["spec"]["ingress"][0]["from"][0]["podSelector"]["matchLabels"][label::REF],
        "pr-7"
    );
}
