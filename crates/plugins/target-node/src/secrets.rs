//! What a node asks One for its processes' secrets (spec 025 / H04 decision 12): the
//! value of a variable, or the content of a file, that a release names. The node holds a
//! reference only (the release, the process, the variable's name or the file's path); One
//! answers only for a release of a resource that runs on that server, reads the reference from
//! the release itself (never an address the node sends), and fetches the value from the secrets
//! backend just in time. Nothing is kept: the value lives in the answer and the node's memory.

use async_trait::async_trait;
use ever_one_deploy_api::workload::{Process, SecretRef, Workload};
use ever_one_deploy_api::workload_target::TargetDirectory;
use ever_one_node_proto::command::{ErrorCode, Outcome};
use ever_one_node_proto::runtime::{NEXT_KEY, SecretAnswer, SecretAsk, SecretKind};
use ever_one_resources_api::slots::{ResourceCatalog, ResourceSpecs};
use ever_one_secrets_api::config::ConfigResolver;
use serde_json::Value;

/// The `secret.value` answer.
pub(crate) struct SecretValues {
    /// The resources (their workspace and placement).
    pub(crate) specs: ResourceSpecs,
    /// The targets (a node target's server).
    pub(crate) directory: TargetDirectory,
    /// The releases.
    pub(crate) catalog: ResourceCatalog,
    /// Where secret values live.
    pub(crate) config: ConfigResolver,
    /// Encrypted volumes' keys (spec 034 / H13), from the `volumes` plugin.
    pub(crate) keys: ever_one_deploy_api::volume_target::VolumeKeys,
}

/// Whether a `volume` resource's spec asks for encryption (`true` or `"required"`).
fn encrypted(spec: &Value) -> bool {
    matches!(spec.get("encrypted"), Some(Value::Bool(true)))
        || spec.get("encrypted").and_then(Value::as_str) == Some("required")
}

/// A `volume` resource's size in GiB, as its spec says (`size_gib`, else the legacy `size_mib`).
fn size_gib(spec: &Value) -> u32 {
    let read = |k: &str| {
        spec.get(k)
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
    };
    read("size_gib")
        .or_else(|| read("size_mib").map(|mib| mib.div_ceil(1024)))
        .unwrap_or(1)
        .max(1)
}

#[async_trait]
impl ever_one_node_proto::AskHandler for SecretValues {
    async fn answer(&self, server: &str, payload: &Value) -> Outcome {
        let Ok(ask) = serde_json::from_value::<SecretAsk>(payload.clone()) else {
            return Outcome::error(
                ErrorCode::INVALID,
                "a `secret.value` names a workspace, a resource, a process, a release, a secret \
                 and its kind",
            );
        };
        match self.value(server, &ask).await {
            Ok(value) => Outcome::Ok {
                value: serde_json::to_value(SecretAnswer { value }).unwrap_or(Value::Null),
            },
            Err((code, message)) => Outcome::error(code, message),
        }
    }
}

impl SecretValues {
    /// An encrypted volume's key (spec 034 / H13 decision 19): only for a `volume` resource
    /// placed on the asking server whose spec asks for encryption. The store makes it on the
    /// first lease.
    async fn volume_key(
        &self,
        server: &str,
        ask: &SecretAsk,
    ) -> Result<String, (&'static str, String)> {
        let failed = |e: ever_one_core::OneError| (ErrorCode::FAILED, e.to_string());
        let resource = ask.secret.secret.as_str();
        let snapshot = crate::status::placed_on(&self.specs, &self.directory, server, resource)
            .await
            .map_err(failed)?
            .filter(|s| s.kind == "volume")
            .ok_or_else(|| {
                (
                    ErrorCode::FORBIDDEN,
                    format!("no volume `{resource}` is on this server"),
                )
            })?;
        if !encrypted(&snapshot.spec) {
            return Err((
                ErrorCode::INVALID,
                format!("the volume `{resource}` is not encrypted: it has no key"),
            ));
        }
        let store = self.keys.get().ok_or_else(|| {
            (
                ErrorCode::UNSUPPORTED,
                "encrypted volumes need the `volumes` plugin, which keeps their keys".to_owned(),
            )
        })?;
        // The current key (made on the first lease), or a given version: the current one or a
        // rotation's next one (decision 21); `ref` names the version.
        if ask.secret.release.is_empty() {
            return store
                .lease(snapshot.workspace, resource, size_gib(&snapshot.spec))
                .await
                .map_err(failed);
        }
        // The next key of the rotation under way, for a node that opens the volume meanwhile
        //.
        let version: u32 = if ask.secret.release == NEXT_KEY {
            store
                .rotation(snapshot.workspace, resource)
                .await
                .map_err(failed)?
                .ok_or_else(|| {
                    (
                        ErrorCode::NOT_FOUND,
                        format!("no key rotation of the volume `{resource}` is under way"),
                    )
                })?
                .to_version
        } else {
            ask.secret.release.parse().map_err(|_| {
                (
                    ErrorCode::INVALID,
                    format!("`{}` is not a key version", ask.secret.release),
                )
            })?
        };
        store
            .lease_version(snapshot.workspace, resource, version)
            .await
            .map_err(failed)?
            .ok_or_else(|| {
                (
                    ErrorCode::NOT_FOUND,
                    format!("the volume `{resource}` has no key version {version}"),
                )
            })
    }

    async fn value(&self, server: &str, ask: &SecretAsk) -> Result<String, (&'static str, String)> {
        if ask.kind == SecretKind::VolumeKey {
            return self.volume_key(server, ask).await;
        }
        let failed = |e: ever_one_core::OneError| (ErrorCode::FAILED, e.to_string());
        // A per-ref instance (`res_x@ref`) reads its resource's secrets.
        let resource = ask.resource.split('@').next().unwrap_or_default();
        let snapshot = crate::status::placed_on(&self.specs, &self.directory, server, resource)
            .await
            .map_err(failed)?
            .filter(|s| s.workspace.to_string() == ask.workspace)
            .ok_or_else(|| {
                (
                    ErrorCode::FORBIDDEN,
                    format!("`{resource}` does not run on this server"),
                )
            })?;
        let release = self
            .catalog
            .release(snapshot.workspace, &ask.secret.release)
            .await
            .map_err(failed)?
            .filter(|r| r.resource_id == resource)
            .ok_or_else(|| {
                (
                    ErrorCode::FORBIDDEN,
                    format!("`{}` is not a release of `{resource}`", ask.secret.release),
                )
            })?;
        // A file volume's files are the processes' files on the node, at their joined paths.
        let workload = crate::compile::lowered(&release.workload);
        let found = reference(&workload, &ask.process, ask.kind, &ask.secret.secret)
            .map_err(|why| (ErrorCode::NOT_FOUND, why))?;
        if found.pinned.is_empty() {
            return Err((
                ErrorCode::INVALID,
                format!(
                    "`{}` in `{}` is a reference by name: cut a new release, which pins where \
                     its value lives",
                    ask.secret.secret, ask.secret.release
                ),
            ));
        }
        let value = self
            .config
            .materialize(snapshot.workspace, &found.pinned)
            .await
            .map_err(failed)?;
        Ok(value.expose().to_owned())
    }
}

/// The secret reference `name` (a variable's name, or a file's path) of `kind` in `process` of
/// `workload`. A process the release does not name (a release command runs as a one-off copy of
/// one) takes the reference that every process naming it agrees on.
pub(crate) fn reference<'a>(
    workload: &'a Workload,
    process: &str,
    kind: SecretKind,
    name: &str,
) -> Result<&'a SecretRef, String> {
    let of = |p: &'a Process| -> Option<&'a SecretRef> {
        match kind {
            SecretKind::Env => p
                .env
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| e.secret_ref.as_ref()),
            SecretKind::File => p
                .files
                .iter()
                .find(|f| f.mount_path == name)
                .and_then(|f| f.secret_ref.as_ref()),
            // A volume's key is not a release's (see `volume_key`).
            SecretKind::VolumeKey => None,
        }
    };
    if let Some(p) = workload.processes.iter().find(|p| p.name == process) {
        return of(p).ok_or_else(|| format!("`{process}` names no secret `{name}`"));
    }
    let mut found = workload.processes.iter().filter_map(of);
    let first = found
        .next()
        .ok_or_else(|| format!("the release names no secret `{name}`"))?;
    if found.all(|other| other == first) {
        Ok(first)
    } else {
        Err(format!(
            "the release's processes name different secrets `{name}`; ask for one of them"
        ))
    }
}

#[cfg(test)]
mod tests {
    use ever_one_deploy_api::workload::Workload;
    use ever_one_node_proto::runtime::SecretKind;
    use serde_json::json;

    use super::reference;

    fn pinned(address: &str) -> serde_json::Value {
        json!({ "name": "DB", "pinned": [{ "secret": {
            "backend": "ever", "address": address, "version": "3" } }] })
    }

    #[test]
    fn a_reference_comes_from_the_release_not_from_the_node() {
        let workload: Workload = serde_json::from_value(json!({ "processes": [
            { "name": "web",
              "image": { "registry": "ghcr.io", "repository": "acme/web",
                         "digest": format!("sha256:{}", "a".repeat(64)) },
              "env": [ { "name": "PLAIN", "value": "x" },
                       { "name": "DATABASE_URL", "secret_ref": pinned("db/url") } ],
              "files": [ { "mount_path": "/etc/app/key.pem", "mode": 256,
                           "secret_ref": pinned("tls/key") } ] },
            { "name": "worker",
              "image": { "registry": "ghcr.io", "repository": "acme/web",
                         "digest": format!("sha256:{}", "a".repeat(64)) },
              "env": [ { "name": "DATABASE_URL", "secret_ref": pinned("db/url") } ] },
        ] }))
        .unwrap();
        let env = reference(&workload, "web", SecretKind::Env, "DATABASE_URL").unwrap();
        assert_eq!(env.pinned.len(), 1);
        let file = reference(&workload, "web", SecretKind::File, "/etc/app/key.pem").unwrap();
        assert_ne!(file, env);
        // A plain variable is not a secret; a name the process lacks is refused.
        assert!(reference(&workload, "web", SecretKind::Env, "PLAIN").is_err());
        assert!(reference(&workload, "worker", SecretKind::File, "/etc/app/key.pem").is_err());
        // A release command's one-off: every process agrees on `DATABASE_URL`.
        assert_eq!(
            reference(&workload, "release", SecretKind::Env, "DATABASE_URL").unwrap(),
            env
        );
        assert!(reference(&workload, "release", SecretKind::Env, "OTHER").is_err());
    }
}
