//! Scaling and disruption objects (spec 028 / H07 decision 18): a process's `autoscale` policy
//! as a `HorizontalPodAutoscaler` (v2), and a `PodDisruptionBudget` for a process that runs two
//! or more replicas, so a node drain keeps one serving.
//!
//! This is the one place a policy becomes objects: spec H38's shared policy mapping replaces the
//! policy this function reads, not its callers.

use ever_one_deploy_api::workload::{Autoscale, Process};
use serde_json::{Value, json};

use crate::names::label;
use crate::standard::{Context, process_object_name};

/// How long the autoscaler waits before it scales down (long-lived connections drain).
pub const SCALE_DOWN_STABILISATION_SECONDS: u32 = 300;

/// The autoscaler of `process`, when it has a policy.
#[must_use]
pub fn autoscaler(process: &Process, cx: &Context) -> Option<Value> {
    let policy: &Autoscale = process.autoscale.as_ref()?;
    let name = process_object_name(cx, &process.name);
    let mut metrics = vec![json!({
        "type": "Resource",
        "resource": { "name": "cpu",
                      "target": { "type": "Utilization", "averageUtilization": policy.cpu_target_pct } },
    })];
    if let Some(memory) = policy.memory_target_pct {
        metrics.push(json!({
            "type": "Resource",
            "resource": { "name": "memory",
                          "target": { "type": "Utilization", "averageUtilization": memory } },
        }));
    }
    Some(json!({
        "apiVersion": "autoscaling/v2",
        "kind": "HorizontalPodAutoscaler",
        "metadata": {
            "name": name,
            "namespace": cx.namespace,
            "labels": labels(cx, &process.name),
        },
        "spec": {
            "scaleTargetRef": { "apiVersion": "apps/v1", "kind": "Deployment", "name": name },
            "minReplicas": policy.min,
            "maxReplicas": policy.max,
            "metrics": metrics,
            "behavior": { "scaleDown": {
                "stabilizationWindowSeconds": SCALE_DOWN_STABILISATION_SECONDS,
            } },
        },
    }))
}

/// The disruption budget of `process`: one replica may go at a time, for a process that runs
/// two or more (or whose policy keeps two or more); none for a single replica, which a budget
/// would only keep a node from draining.
#[must_use]
pub fn disruption_budget(process: &Process, cx: &Context) -> Option<Value> {
    let least = process
        .autoscale
        .as_ref()
        .map_or(process.replicas, |a| a.min);
    if least < 2 {
        return None;
    }
    let mut selector = cx.selector();
    selector.insert(
        label::PROCESS.to_owned(),
        crate::names::label_value(&process.name),
    );
    Some(json!({
        "apiVersion": "policy/v1",
        "kind": "PodDisruptionBudget",
        "metadata": {
            "name": process_object_name(cx, &process.name),
            "namespace": cx.namespace,
            "labels": labels(cx, &process.name),
        },
        "spec": {
            "maxUnavailable": 1,
            "unhealthyPodEvictionPolicy": "AlwaysAllow",
            "selector": { "matchLabels": selector },
        },
    }))
}

fn labels(cx: &Context, process: &str) -> Value {
    let mut out = serde_json::Map::new();
    for (k, v) in cx.selector() {
        out.insert(k, Value::String(v));
    }
    out.insert(
        label::MANAGED_BY.to_owned(),
        json!(crate::names::MANAGED_BY),
    );
    out.insert(
        label::PROCESS.to_owned(),
        json!(crate::names::label_value(process)),
    );
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::Workload;
    use serde_json::json;

    use super::{autoscaler, disruption_budget};
    use crate::standard::{Context, Owner, render};

    fn cx() -> Context {
        Context::new(
            "ns",
            Owner {
                workspace: "ws".into(),
                project: "prj".into(),
                environment: "env".into(),
                resource: "res_1".into(),
                instance: None,
            },
        )
    }

    fn workload(replicas: u32, autoscale: Option<serde_json::Value>) -> Workload {
        let mut process = json!({ "name": "web", "replicas": replicas,
            "image": { "registry": "r", "repository": "x", "digest": format!("sha256:{}", "a".repeat(64)) } });
        if let Some(policy) = autoscale {
            process["autoscale"] = policy;
        }
        serde_json::from_value(json!({ "processes": [process] })).unwrap()
    }

    /// Decision 18: a policy is an HPA with its bounds and a slow scale-down; the Deployment then
    /// leaves `replicas` to it (no fight over the field).
    #[test]
    fn a_policy_is_an_autoscaler_that_owns_the_replica_count() {
        let w = workload(
            2,
            Some(json!({ "min": 2, "max": 6, "memory_target_pct": 80 })),
        );
        let hpa = autoscaler(&w.processes[0], &cx()).unwrap();
        assert_eq!(hpa["spec"]["minReplicas"], 2);
        assert_eq!(hpa["spec"]["maxReplicas"], 6);
        assert_eq!(
            hpa["spec"]["metrics"][0]["resource"]["target"]["averageUtilization"],
            70
        );
        assert_eq!(hpa["spec"]["metrics"][1]["resource"]["name"], "memory");
        assert_eq!(
            hpa["spec"]["behavior"]["scaleDown"]["stabilizationWindowSeconds"],
            300
        );
        let set = render(&w, &cx()).unwrap();
        let d = &set.of_kind("Deployment").next().unwrap().body;
        assert!(
            d["spec"].get("replicas").is_none(),
            "the autoscaler owns the count"
        );
        assert_eq!(set.of_kind("HorizontalPodAutoscaler").count(), 1);
        // The control: without a policy the Deployment holds its count and there is no HPA.
        let fixed = render(&workload(2, None), &cx()).unwrap();
        assert_eq!(
            fixed.of_kind("Deployment").next().unwrap().body["spec"]["replicas"],
            2
        );
        assert_eq!(fixed.of_kind("HorizontalPodAutoscaler").count(), 0);
    }

    #[test]
    fn a_budget_keeps_one_serving_only_where_there_are_two() {
        assert!(disruption_budget(&workload(1, None).processes[0], &cx()).is_none());
        let pdb = disruption_budget(&workload(3, None).processes[0], &cx()).unwrap();
        assert_eq!(pdb["spec"]["maxUnavailable"], 1);
        assert_eq!(pdb["spec"]["unhealthyPodEvictionPolicy"], "AlwaysAllow");
        // A policy's minimum decides, not the starting count.
        let scaled = workload(1, Some(json!({ "min": 2, "max": 4 })));
        assert!(disruption_budget(&scaled.processes[0], &cx()).is_some());
    }
}
