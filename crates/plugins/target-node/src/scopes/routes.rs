//! Evidence supplied by a successful edge.apply. Never reconstruct a workload
//! route from the resource's current spec. A refresh changes bindings or TLS,
//! and can invalidate an earlier receipt but cannot create a missing one.

use std::collections::{BTreeMap, BTreeSet};

use ever_one_deploy_api::workload::Workload;
use ever_one_deploy_api::workload_target::{PartObserved, Subject};
use ever_one_edge_api::EdgeState;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Sent;
use crate::{compile, edge};

#[derive(Serialize, Deserialize)]
pub(crate) struct Receipt {
    pub(super) generation: u64,
    hashes: BTreeMap<String, String>,
}

fn hosts<'a>(state: &'a EdgeState, subject: &Subject, name: &str) -> BTreeSet<&'a str> {
    let id = edge::route_id(subject, name);
    state
        .http_routes
        .iter()
        .filter(|r| edge::of_route(&r.id, &id) && !r.upstreams.is_empty())
        .flat_map(|r| r.hosts.iter().map(String::as_str))
        .filter(|h| !h.is_empty())
        .collect()
}

impl Receipt {
    pub(crate) fn applied(
        subject: &Subject,
        workload: &Workload,
        state: &EdgeState,
        answer: &Value,
    ) -> Option<Self> {
        if answer["generation"].as_u64() != Some(state.generation) || workload.routes.is_empty() {
            return None;
        }
        let hashes = workload
            .routes
            .iter()
            .filter(|route| {
                let held = hosts(state, subject, &route.name);
                !held.is_empty() && route.hosts.iter().all(|h| held.contains(h.as_str()))
            })
            .map(|r| (r.name.clone(), compile::part_hash(r)))
            .collect();
        Some(Self {
            generation: state.generation,
            hashes,
        })
    }

    pub(crate) fn refreshed(
        mut self,
        sent: &Sent,
        state: &EdgeState,
        answer: &Value,
    ) -> Option<Self> {
        if self.generation != sent.state.generation
            || state.generation <= self.generation
            || answer["generation"].as_u64() != Some(state.generation)
        {
            return None;
        }
        self.hashes.retain(|name, _| {
            let before = hosts(&sent.state, &sent.subject, name);
            let held = hosts(state, &sent.subject, name);
            !before.is_empty() && before.is_subset(&held)
        });
        self.generation = state.generation;
        Some(self)
    }

    pub(crate) fn observed(sent: &Sent, receipt: Option<&Self>) -> Vec<PartObserved> {
        let receipt = receipt.filter(|r| r.generation == sent.state.generation);
        sent.declared
            .iter()
            .map(|(name, declared)| {
                let hash = receipt
                    .and_then(|r| r.hashes.get(name))
                    .filter(|_| {
                        let held = hosts(&sent.state, &sent.subject, name);
                        !held.is_empty() && declared.iter().all(|h| held.contains(h.as_str()))
                    })
                    .cloned();
                PartObserved {
                    name: name.clone(),
                    hash,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_one_core::WorkspaceId;
    use ever_one_edge_api::{HttpRoute, Upstream};
    use serde_json::json;

    fn fixture() -> (Sent, Workload) {
        let subject = Subject::new(WorkspaceId::new(), "prj_a", "env_a", "res_a");
        let workload:Workload=serde_json::from_value(json!({
            "processes":[{"name":"web","image":{"registry":"registry.test","repository":"acme/web",
              "digest":format!("sha256:{}","1".repeat(64))},"ports":[{"name":"http","port":8080}],"replicas":1}],
            "routes":[{"name":"home","process":"web","port":"http","hosts":["app.test"]}]
        })).unwrap();
        let http = HttpRoute::new(
            edge::route_id(&subject, "home"),
            &["app.test"],
            vec![Upstream {
                process: "env_a/res_a/web".into(),
                port: 8080,
                address: None,
            }],
        );
        (
            Sent {
                subject,
                declared: BTreeMap::from([("home".into(), vec!["app.test".into()])]),
                state: EdgeState {
                    generation: 7,
                    http_routes: vec![http],
                    ..Default::default()
                },
            },
            workload,
        )
    }

    #[test]
    fn only_a_current_acknowledgment_covering_the_route_supplies_its_hash() {
        let (mut sent, workload) = fixture();
        let applied =
            |s: &Sent, answer: Value| Receipt::applied(&s.subject, &workload, &s.state, &answer);
        for answer in [
            json!({"applied":true}),
            json!({"generation":6}),
            json!({"generation":8}),
        ] {
            assert!(applied(&sent, answer).is_none());
        }
        let receipt = applied(&sent, json!({"generation":7})).unwrap();
        assert_eq!(
            Receipt::observed(&sent, Some(&receipt))[0].hash,
            Some(compile::part_hash(&workload.routes[0]))
        );
        assert_eq!(Receipt::observed(&sent, None)[0].hash, None);
        sent.state.generation = 8;
        assert_eq!(Receipt::observed(&sent, Some(&receipt))[0].hash, None);
        sent.state.http_routes[0].hosts = vec!["another.test".into()];
        let denied = applied(&sent, json!({"generation":8})).unwrap();
        assert_eq!(Receipt::observed(&sent, Some(&denied))[0].hash, None);
    }

    #[test]
    fn a_refresh_that_drops_a_host_invalidates_the_receipt_until_an_apply() {
        let (mut sent, workload) = fixture();
        sent.state.http_routes[0].hosts.push("bound.test".into());
        let receipt = Receipt::applied(
            &sent.subject,
            &workload,
            &sent.state,
            &json!({"generation":7}),
        )
        .unwrap();
        let mut removed = sent.state.clone();
        removed.generation += 1;
        removed.http_routes[0].hosts.pop();
        let lost = receipt
            .refreshed(&sent, &removed, &json!({"generation":8}))
            .unwrap();
        sent.state = removed;
        assert_eq!(Receipt::observed(&sent, Some(&lost))[0].hash, None);
        let mut restored = sent.state.clone();
        restored.generation += 1;
        restored.http_routes[0].hosts.push("bound.test".into());
        let still_missing = lost
            .refreshed(&sent, &restored, &json!({"generation":9}))
            .unwrap();
        sent.state = restored;
        assert_eq!(Receipt::observed(&sent, Some(&still_missing))[0].hash, None);
    }
}
