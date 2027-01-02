//! Spec 035 / H14 on the fake host: a database an operator runs, on a flat `GitOps` target, is the
//! operator's objects, its `Secret`s as `ExternalSecret`s over the target's store, and its
//! instances' policy; the values the store reads are copied into the `openbao` backend first.

use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::http::{Method, StatusCode};
use ever_one_deploy_api::workload::{SECRET_REFS_ANNOTATION, Workload};
use ever_one_deploy_api::workload_target::{
    IdempotencyKey, Subject, TargetCx, TargetDirectory, TargetError, TargetKind, TargetRow,
    WorkloadTargets,
};
use ever_one_secrets_api::{
    KvLocation, SecretMeta, SecretTarget, SecretValue, SecretsBackend, SecretsBackends,
    SecretsError,
};
use serde_json::json;

use super::super::{Client, unique};
use super::{attach_app, enterprise_team};

/// An `openbao` backend of its own, in memory: the entries the target's store reads, by address,
/// and how many times one was written.
#[derive(Default)]
struct Bao {
    values: Mutex<BTreeMap<String, String>>,
    writes: Mutex<usize>,
}

#[async_trait::async_trait]
impl SecretsBackend for Bao {
    fn id(&self) -> &'static str {
        "openbao"
    }

    fn readable(&self) -> bool {
        true
    }

    fn addresses_slots(&self) -> bool {
        true
    }

    fn kv_location(&self) -> Option<KvLocation> {
        Some(KvLocation {
            mount: "kv".into(),
            prefix: "ever-one".into(),
        })
    }

    async fn list(
        &self,
        _target: &SecretTarget,
        _environment: Option<&str>,
    ) -> Result<Vec<SecretMeta>, SecretsError> {
        Ok(Vec::new())
    }

    async fn set(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
        value: &SecretValue,
    ) -> Result<(), SecretsError> {
        self.values
            .lock()
            .unwrap()
            .insert(target.address(environment, name), value.expose().to_owned());
        *self.writes.lock().unwrap() += 1;
        Ok(())
    }

    async fn delete(
        &self,
        target: &SecretTarget,
        environment: &str,
        name: &str,
    ) -> Result<bool, SecretsError> {
        Ok(self
            .values
            .lock()
            .unwrap()
            .remove(&target.address(environment, name))
            .is_some())
    }

    async fn resolve(
        &self,
        target: &SecretTarget,
        environment: &str,
        names: &[String],
    ) -> Result<BTreeMap<String, SecretValue>, SecretsError> {
        let values = self.values.lock().unwrap();
        Ok(names
            .iter()
            .filter_map(|n| {
                values
                    .get(&target.address(environment, n))
                    .map(|v| (n.clone(), SecretValue::new(v.clone())))
            })
            .collect())
    }
}

/// A `GitOps` target attached by `alice` with `body`, as the directory holds it (its settings).
async fn gitops_target(
    alice: &mut Client,
    directory: &TargetDirectory,
    body: serde_json::Value,
) -> TargetRow {
    let (status, target) = alice
        .call(Method::POST, "/v1/kubernetes/gitops", Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{target}");
    directory
        .resolve(target["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap()
}

/// A-H14-3's flat half: refused at plan while the installation has no `openbao` backend or the
/// target can say no API server address; then one change request with the operator's objects, the
/// `ExternalSecret` naming the store's entry, and the policy, never a `Secret`; the value copied
/// into the store before it, once; the target answering the namespace it writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one scenario: refused, proposed with the copy, merged, proposed again"
)]
async fn an_operators_database_on_a_gitops_target_is_its_objects_and_store() {
    let Some(app) = attach_app().await else {
        return;
    };
    let mut alice = app.sign_in(&unique("gitopsdb")).await;
    let team = enterprise_team(&app, &mut alice).await;
    let ws: ever_one_core::WorkspaceId = team.parse().unwrap();
    let (status, con) = alice
        .call(
            Method::POST,
            "/v1/sources/connections",
            Some(json!({ "host": "fake", "kind": "installation", "installation": "fake-installation" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{con}");
    let tag = ulid::Ulid::new().to_string().to_lowercase()[20..].to_owned();
    let name = format!("gitopsdb-{tag}");
    let fake = ever_one_plugin_vcs_fake::scripted::FakeHost::new();
    let repo = fake
        .fake()
        .create_with("fake-org", &name, &[("README.md", "# deploy\n")])
        .expect("a fresh repository");
    let resources = app.assembled.composition.host.resources();
    let directory = resources.get::<TargetDirectory>().unwrap();
    let body = |name: &str| {
        json!({ "name": name, "connection": con["id"], "host": "fake",
                "repository": format!("fake-org/{}", repo.repo), "path": "apps" })
    };
    let mut deploy = body("deploy");
    deploy["api_server_addresses"] = json!(["10.0.0.1:6443"]);
    let row = gitops_target(&mut alice, &directory, deploy).await;
    assert_eq!(row.config["layout"], "flat");
    let blind = gitops_target(&mut alice, &directory, body("blind")).await;
    let adapter = resources
        .get::<WorkloadTargets>()
        .and_then(|t| t.get(TargetKind::Gitops))
        .expect("the gitops adapter is registered");
    let subject = Subject::new(
        ws,
        format!("prj_{tag}"),
        format!("env_{tag}"),
        format!("res_{tag}"),
    );

    // The role's password, where a database keeps it: the installation's `ever` backend.
    let backends = resources.get::<SecretsBackends>().unwrap();
    let slot = SecretTarget {
        workspace: ws,
        project: None,
        actor: None,
        slot: Some(format!("db_{tag}")),
    };
    let password = format!("pw-{}", ulid::Ulid::new());
    backends
        .get("ever")
        .unwrap()
        .set(
            &slot,
            "_",
            "MAIN_APP_PASSWORD",
            &SecretValue::new(password.clone()),
        )
        .await
        .unwrap();
    let address = slot.address("_", "MAIN_APP_PASSWORD");
    let refs = json!({ "password": { "name": "DB_MAIN_APP_PASSWORD", "pinned": [
        { "secret": { "backend": "ever", "address": address } }] } })
    .to_string();
    let workload: Workload = serde_json::from_value(json!({ "cluster_objects": [
        { "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
          "metadata": { "name": "main" }, "spec": { "instances": 1 } },
        { "apiVersion": "v1", "kind": "Secret", "type": "kubernetes.io/basic-auth",
          "metadata": { "name": "main-app", "annotations": { SECRET_REFS_ANNOTATION: refs } },
          "stringData": { "username": "main_app" } }] }))
    .unwrap();
    let propose = |row: TargetRow, key: &'static str| {
        let (adapter, subject, workload) = (adapter.clone(), subject.clone(), workload.clone());
        async move {
            let observed = adapter.observe(&TargetCx::new(), &row, &subject).await?;
            let plan = adapter
                .plan(&TargetCx::new(), &row, &workload, &observed)
                .await?;
            adapter
                .apply(&TargetCx::new(), &row, &plan, IdempotencyKey::derived(key))
                .await
        }
    };
    let refused = |result: Result<_, TargetError>, says: &str| match result {
        Err(TargetError::Invalid(why)) => assert!(why.contains(says), "{why}"),
        other => panic!("refused with `{says}`: {other:?}"),
    };

    // ── no `openbao` backend: refused, nothing written ──
    refused(
        propose(row.clone(), "op:0").await,
        "operator_secret_store: this installation has no `openbao` secrets backend",
    );
    let bao = std::sync::Arc::new(Bao::default());
    backends.register(bao.clone()).unwrap();
    // ── no API server address to open the instances' policy to: refused ──
    refused(propose(blind, "op:b").await, "operator_policy:");
    assert_eq!(
        fake.fake().change_requests(&repo),
        [] as [ever_one_vcs_api::PullRequestInfo; 0]
    );
    assert_eq!(*bao.writes.lock().unwrap(), 0);

    // ── proposed: the objects, the store's entry, the policy; the value copied first ──
    let first = propose(row.clone(), "op:1").await.unwrap();
    assert!(!first.replayed, "{first:?}");
    let requests = fake.fake().change_requests(&repo);
    assert_eq!(requests.len(), 1, "one change request");
    let on_branch = fake.fake().files_at(&repo, &requests[0].head_ref);
    let namespace = adapter
        .service_namespace(&row, &subject)
        .await
        .unwrap()
        .expect("a flat target answers the namespace it writes");
    let folder = format!("apps/{namespace}");
    let names: Vec<&str> = on_branch
        .keys()
        .filter_map(|p| p.strip_prefix(&format!("{folder}/")))
        .collect();
    for wanted in [
        "cluster-main.yaml",
        "externalsecret-main-app.yaml",
        "kustomization.yaml",
    ] {
        assert!(names.contains(&wanted), "{wanted}: {names:?}");
    }
    assert!(
        names
            .iter()
            .any(|n| n.starts_with("networkpolicy-") && n.contains("operator")),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|n| n.starts_with("secret-")),
        "no Secret, no value in Git: {names:?}"
    );
    assert!(
        on_branch.values().all(|text| !text.contains(&password)),
        "the password is nowhere in the repository"
    );
    let external: serde_json::Value =
        serde_json::from_str(&on_branch[&format!("{folder}/externalsecret-main-app.yaml")])
            .unwrap();
    assert_eq!(
        external["spec"]["data"][0]["remoteRef"]["key"],
        format!("ever-one/{address}")
    );
    assert_eq!(external["spec"]["secretStoreRef"]["name"], "openbao");
    let policy = on_branch
        .iter()
        .find(|(p, _)| p.contains("/networkpolicy-") && p.contains("operator"))
        .unwrap()
        .1;
    assert!(policy.contains("10.0.0.1/32"), "{policy}");
    assert!(
        bao.values.lock().unwrap().get(&address) == Some(&password),
        "the store holds the role's password at its address"
    );
    assert_eq!(*bao.writes.lock().unwrap(), 1);

    // ── merged, then the same release again: nothing new, and the copy is not written again ──
    fake.fake()
        .merge_change_request(&repo, requests[0].number)
        .unwrap();
    propose(row.clone(), "op:2").await.unwrap();
    assert_eq!(fake.fake().change_requests(&repo).len(), 1);
    assert_eq!(
        *bao.writes.lock().unwrap(),
        1,
        "a held value is left as it is"
    );
}
