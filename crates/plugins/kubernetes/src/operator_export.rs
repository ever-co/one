//! Spec 035 / H14: a workload an operator runs, written to a flat `GitOps` target. Its files in the
//! resource's namespace folder are:
//!
//! - the operator's objects as a cluster target applies them (`standard::operator`: the
//!   resource's namespace and labels);
//! - each of its `Secret`s as an `ExternalSecret` over the store the target names
//!   (`external_store`), which makes the `Secret` from the entries the installation's `openbao`
//!   backend keeps (`<prefix>/<address>`, field `value`): a key whose reference mixes text and
//!   values is the template that joins them. A value that lives in another backend is copied
//!   there when the change is proposed ([`Export::copies`]), at the same address;
//! - the policy of the operator's instances, with the API server's addresses the target's
//!   observer cluster reads or its settings state.
//!
//! Nothing here reads or writes a value: the files name where the values are.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use ever_one_deploy_api::workload::{SecretAddress, SecretPiece, Workload};
use ever_one_k8s_render::fleet_v1::json::pretty;
use ever_one_k8s_render::standard::{self, OperatorSecret};
use ever_one_k8s_render::{layout, names, policy};
use ever_one_secrets_api::KvLocation;
use serde_json::{Map, Value, json};

use crate::fleet_attach::Store;

/// The secrets backend whose values the target's store reads.
pub(crate) const BACKEND: &str = ever_one_secrets_api::ids::OPENBAO;

/// The `CloudNativePG` label that has its operator reload a `Secret` that changed.
const CNPG_RELOAD: &str = "cnpg.io/reload";

/// What a flat `GitOps` target writes for a workload an operator runs.
#[derive(Debug, Default)]
pub(crate) struct Export {
    /// The file's name in the namespace's folder → its YAML.
    pub(crate) files: BTreeMap<String, String>,
    /// The values the store must hold that live in another backend: each is copied into the
    /// `openbao` backend, at the same address, before the change is proposed.
    pub(crate) copies: Vec<SecretAddress>,
}

/// The entry of the store that holds the value at `address` of the `openbao` backend.
pub(crate) fn remote_key(location: &KvLocation, address: &str) -> String {
    let prefix = location.prefix.trim_matches('/');
    if prefix.is_empty() {
        address.to_owned()
    } else {
        format!("{prefix}/{address}")
    }
}

/// The files of `workload`, which an operator runs, in `cx`'s namespace: its objects, its
/// `Secret`s as `ExternalSecret`s over `store`, and its instances' policy with the API server at
/// `api` (each `(address, port)`).
///
/// # Errors
/// What the operator's render refuses, and a reference the store cannot carry, by name.
pub(crate) fn export(
    workload: &Workload,
    cx: &standard::Context,
    store: &Store<'_>,
    api: &[(String, u16)],
) -> Result<Export, String> {
    let (objects, secrets) = standard::operator(workload, cx).map_err(|r| r.join("; "))?;
    let profile = standard::operator_profile(workload);
    let reload = profile.is_some_and(|p| p.api_group == "postgresql.cnpg.io");
    let mut out = Export {
        files: layout::files(&objects),
        copies: Vec::new(),
    };
    for secret in &secrets {
        let (object, copies) = external_secret(secret, store, reload)?;
        let name = object["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        out.files
            .insert(layout::file_name("ExternalSecret", &name), pretty(&object));
        out.copies.extend(copies);
    }
    if let Some(profile) = profile {
        let name = names::child_name(&cx.resource_name(), "operator");
        let object = policy::operator_policy(
            &name,
            &cx.namespace,
            &cx.selector(),
            profile.namespace,
            profile.instance_port,
            api,
        );
        out.files
            .insert(layout::file_name("NetworkPolicy", &name), pretty(&object));
    }
    out.copies.sort();
    out.copies.dedup();
    Ok(out)
}

/// `secret` as the `ExternalSecret` that makes it from `store`, and the values to copy there.
fn external_secret(
    secret: &OperatorSecret,
    store: &Store<'_>,
    reload: bool,
) -> Result<(Value, Vec<SecretAddress>), String> {
    let body = &secret.body;
    let name = body["metadata"]["name"].as_str().unwrap_or_default();
    let mut data = Vec::new();
    let mut template = Map::new();
    let mut copies = Vec::new();
    for (key, value) in body["stringData"].as_object().into_iter().flatten() {
        template.insert(key.clone(), value.clone());
    }
    for (key, reference) in &secret.refs {
        if reference.pinned.is_empty() {
            return Err(format!(
                "Secret/{name}/{key}: its reference `{}` names no stored value",
                reference.name
            ));
        }
        let mut text = String::new();
        for (i, piece) in reference.pinned.iter().enumerate() {
            match piece {
                SecretPiece::Text(plain) if plain.contains("{{") || plain.contains("}}") => {
                    return Err(format!(
                        "Secret/{name}/{key}: its text holds `{{{{` or `}}}}`, which the store's template would read as its own"
                    ));
                }
                SecretPiece::Text(plain) => text.push_str(plain),
                SecretPiece::Secret(at) => {
                    let secret_key = format!("{key}-{i}");
                    data.push(json!({
                        "secretKey": secret_key,
                        "remoteRef": {
                            "conversionStrategy": "Default",
                            "decodingStrategy": "None",
                            "key": remote_key(store.location, &at.address),
                            "metadataPolicy": "None",
                            "property": "value"
                        }
                    }));
                    let _ = write!(text, "{{{{ index . \"{secret_key}\" }}}}");
                    if at.backend != BACKEND {
                        copies.push(SecretAddress {
                            backend: at.backend.clone(),
                            address: at.address.clone(),
                            version: None,
                        });
                    }
                }
            }
        }
        template.insert(key.clone(), Value::String(text));
    }
    let mut labels = body["metadata"]["labels"].clone();
    if !labels.is_object() {
        labels = json!({});
    }
    let mut target_labels = labels.clone();
    if reload {
        target_labels[CNPG_RELOAD] = json!("true");
    }
    let mut target_template = json!({
        "metadata": { "labels": target_labels },
        "data": template
    });
    if let Some(kind) = body["type"].as_str() {
        target_template["type"] = json!(kind);
    }
    Ok((
        json!({
            "apiVersion": "external-secrets.io/v1",
            "kind": "ExternalSecret",
            "metadata": {
                "name": name,
                "namespace": body["metadata"]["namespace"],
                "labels": labels
            },
            "spec": {
                "data": data,
                "refreshInterval": "1h",
                "secretStoreRef": { "kind": "ClusterSecretStore", "name": store.name },
                "target": {
                    "creationPolicy": "Owner",
                    "deletionPolicy": "Retain",
                    "name": name,
                    "template": target_template
                }
            }
        }),
        copies,
    ))
}

/// Where the value at `address` (`<workspace>/<scope>/<environment>/<name>`) is written in a
/// backend: its target (the scope as an address of its own), environment and name.
pub(crate) fn slot_of(
    address: &str,
) -> Option<(ever_one_secrets_api::SecretTarget, String, String)> {
    let mut parts = address.splitn(4, '/');
    let workspace = parts.next()?.parse().ok()?;
    let scope = parts.next().filter(|s| !s.is_empty())?;
    let environment = parts.next().filter(|s| !s.is_empty())?;
    let name = parts.next().filter(|s| !s.is_empty() && !s.contains('/'))?;
    let target = ever_one_secrets_api::SecretTarget {
        workspace,
        project: None,
        actor: None,
        slot: Some(scope.to_owned()),
    };
    (target.address(environment, name) == address)
        .then(|| (target, environment.to_owned(), name.to_owned()))
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::{SECRET_REFS_ANNOTATION, Workload};
    use ever_one_k8s_render::standard;
    use ever_one_secrets_api::KvLocation;
    use serde_json::json;

    use super::{export, slot_of};
    use crate::fleet_attach::Store;

    fn cx() -> standard::Context {
        standard::Context::new(
            "ever-p-production",
            standard::Owner {
                workspace: "ws".into(),
                project: "p".into(),
                environment: "production".into(),
                resource: "res_main".into(),
                instance: None,
            },
        )
    }

    fn workload(ws: &str) -> Workload {
        let password = json!({ "password": { "name": "DB_MAIN_APP_PASSWORD", "pinned": [
            { "secret": { "backend": "ever", "address": format!("{ws}/db_p.production.main/_/MAIN_APP_PASSWORD") } }
        ] }, "url": { "name": "DB_MAIN_APP_URL", "pinned": [
            { "text": "postgres://main_app:" },
            { "secret": { "backend": "openbao", "address": format!("{ws}/db_p.production.main/_/MAIN_APP_PASSWORD") } },
            { "text": "@main-rw.ever-p-production.svc:5432/main" }
        ] } })
        .to_string();
        Workload {
            cluster_objects: vec![
                json!({ "apiVersion": "postgresql.cnpg.io/v1", "kind": "Cluster",
                        "metadata": { "name": "main" }, "spec": { "instances": 1 } }),
                json!({ "apiVersion": "v1", "kind": "Secret", "type": "kubernetes.io/basic-auth",
                        "metadata": { "name": "main-app",
                                      "annotations": { SECRET_REFS_ANNOTATION: password } },
                        "stringData": { "username": "main_app" } }),
            ],
            ..Workload::default()
        }
    }

    /// The operator's objects, its Secret as an `ExternalSecret` over the target's store
    /// (a value of another backend to be copied there, a mixed reference as a template), and its
    /// instances' policy with the API server's addresses.
    #[test]
    fn an_operators_workload_is_its_objects_external_secrets_and_policy() {
        let ws = ever_one_core::WorkspaceId::new().to_string();
        let location = KvLocation {
            mount: "kv".into(),
            prefix: "ever-one".into(),
        };
        let store = Store {
            name: "openbao",
            location: &location,
        };
        let api = [("10.0.0.1".to_owned(), 6443)];
        let out = export(&workload(&ws), &cx(), &store, &api).unwrap();
        let names: Vec<&str> = out.files.keys().map(String::as_str).collect();
        assert!(names.contains(&"cluster-main.yaml"), "{names:?}");
        assert!(names.contains(&"externalsecret-main-app.yaml"), "{names:?}");
        assert!(
            names.iter().any(|n| n.starts_with("networkpolicy-")),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("secret-")),
            "no value in Git: {names:?}"
        );
        let es: serde_json::Value =
            serde_json::from_str(&out.files["externalsecret-main-app.yaml"]).unwrap();
        assert_eq!(es["metadata"]["namespace"], "ever-p-production");
        assert_eq!(
            es["spec"]["secretStoreRef"],
            json!({ "kind": "ClusterSecretStore", "name": "openbao" })
        );
        assert_eq!(
            es["spec"]["data"][0]["remoteRef"]["key"],
            format!("ever-one/{ws}/db_p.production.main/_/MAIN_APP_PASSWORD")
        );
        assert_eq!(es["spec"]["data"][0]["remoteRef"]["property"], "value");
        let template = &es["spec"]["target"]["template"];
        assert_eq!(template["type"], "kubernetes.io/basic-auth");
        assert_eq!(template["metadata"]["labels"]["cnpg.io/reload"], "true");
        assert_eq!(template["data"]["username"], "main_app");
        assert_eq!(template["data"]["password"], "{{ index . \"password-0\" }}");
        assert_eq!(
            template["data"]["url"],
            "postgres://main_app:{{ index . \"url-1\" }}@main-rw.ever-p-production.svc:5432/main"
        );
        assert_eq!(es["spec"]["target"]["deletionPolicy"], "Retain");
        let policy = out
            .files
            .iter()
            .find(|(n, _)| n.starts_with("networkpolicy-"))
            .unwrap()
            .1;
        assert!(
            policy.contains("10.0.0.1/32") && policy.contains("cnpg-system"),
            "{policy}"
        );
        // Only the value in another backend is copied; the `openbao` one is read where it is.
        assert_eq!(out.copies.len(), 1, "{:?}", out.copies);
        assert_eq!(out.copies[0].backend, "ever");

        // A reference that names no stored value is refused by its place.
        let mut bare = workload(&ws);
        bare.cluster_objects[1]["metadata"]["annotations"][SECRET_REFS_ANNOTATION] =
            json!(json!({ "password": { "name": "DB_MAIN_APP_PASSWORD" } }).to_string());
        let why = export(&bare, &cx(), &store, &api).unwrap_err();
        assert!(why.starts_with("Secret/main-app/password:"), "{why}");
    }

    /// A slot's address is its target, environment and name; anything else is not one.
    #[test]
    fn a_slot_address_is_its_target_environment_and_name() {
        let ws = ever_one_core::WorkspaceId::new();
        let address = format!("{ws}/db_p.production.main/_/MAIN_APP_PASSWORD");
        let (target, environment, name) = slot_of(&address).unwrap();
        assert_eq!(target.address(&environment, &name), address);
        assert_eq!(
            (environment.as_str(), name.as_str()),
            ("_", "MAIN_APP_PASSWORD")
        );
        for bad in [
            "not-a-workspace/db/_/X".to_owned(),
            format!("{ws}/db/_"),
            format!("{ws}//_/X"),
            format!("{ws}/db/_/X/Y"),
        ] {
            assert!(slot_of(&bad).is_none(), "{bad}");
        }
    }
}
