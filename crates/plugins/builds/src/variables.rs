//! A build's variables (spec 032 decision 15): the resource's configuration for the build phase
//! (H09: phase `build` or `both`, and the predefined `EVER_ONE_GIT_SHA`, `EVER_ONE_GIT_REF`,
//! `EVER_ONE_BUILD`). Plain values become build arguments, secret ones build secrets. The build
//! block's own `build_args` win over a plain variable of the same name.
//!
//! Names that steer the build engine (`DOCKER_*`, `BUILDKIT_*`) are left out. The fingerprint
//! takes the plain values except the predefined ones (they change every build; the commit is the
//! source's), and each secret's pinned pieces (backend, address, version), never its value.

use std::collections::BTreeMap;

use ever_one_build_api::Sensitive;
use ever_one_build_api::job::RESERVED_ARG_PREFIXES;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_secrets_api::config::{Phase, ReleaseContext, ResolveRequest};
use sha2::{Digest as _, Sha256};

use crate::Deps;

/// The scope H09 gives predefined values.
const PREDEFINED: &str = "predefined";

/// What a build gets from its resource's configuration.
#[derive(Debug, Default, Clone)]
pub(crate) struct BuildVariables {
    /// Plain values, predefined ones included: `--build-arg`.
    pub(crate) args: BTreeMap<String, String>,
    /// Secret values (empty when they were not read).
    pub(crate) secrets: BTreeMap<String, Sensitive>,
    /// What the fingerprint takes of the plain values: the predefined ones left out.
    pub(crate) fingerprint_args: BTreeMap<String, String>,
    /// What the fingerprint takes of each secret: the SHA-256 of its pinned pieces.
    pub(crate) fingerprint_secrets: BTreeMap<String, String>,
    /// Names left out: they steer the build engine.
    pub(crate) skipped: Vec<String>,
}

/// Which build asks.
pub(crate) struct Asking<'a> {
    pub(crate) workspace: WorkspaceId,
    pub(crate) resource: &'a str,
    pub(crate) build: &'a str,
    pub(crate) commit: &'a str,
    pub(crate) git_ref: &'a str,
}

/// The build's variables, with the build block's `build_args` over them; the secret values only
/// when `read_secrets`. Without a configuration resolver, the build block's arguments alone.
///
/// # Errors
/// `Ok(Err(why))` for a configuration that cannot build (H09's own problems, a name that is both
/// a build argument and a secret); `Err` for a resolver that cannot answer now.
pub(crate) async fn resolve(
    deps: &Deps,
    asking: &Asking<'_>,
    build_args: &BTreeMap<String, String>,
    read_secrets: bool,
) -> Result<Result<BuildVariables, String>, OneError> {
    let mut out = BuildVariables::default();
    if deps.config.is_installed() {
        let request = ResolveRequest {
            workspace: asking.workspace,
            resource_id: asking.resource.to_owned(),
            phase: Phase::Build,
            process: None,
            principal: None,
            release: ReleaseContext {
                git_sha: (!asking.commit.is_empty()).then(|| asking.commit.to_owned()),
                git_ref: (!asking.git_ref.is_empty()).then(|| asking.git_ref.to_owned()),
                build_id: Some(asking.build.to_owned()),
                ..ReleaseContext::default()
            },
        };
        let config = match deps.config.resolve(&request).await {
            Ok(config) => config,
            Err(OneError::Invalid(why) | OneError::NotFound(why)) => {
                return Ok(Err(format!("variables: {why}")));
            }
            Err(e) => return Err(e),
        };
        for var in config.env {
            if RESERVED_ARG_PREFIXES
                .iter()
                .any(|p| var.name.starts_with(p))
            {
                out.skipped.push(var.name);
                continue;
            }
            if var.is_secret() {
                let pins = serde_json::to_vec(&var.secret)
                    .map_err(|e| OneError::internal(e.to_string()))?;
                out.fingerprint_secrets
                    .insert(var.name.clone(), hex(&Sha256::digest(&pins)));
                if read_secrets {
                    // A secret that cannot be read (its version gone, its backend refusing it)
                    // fails the build in words; a backend that does not answer now is retried.
                    let value = match deps.config.materialize(asking.workspace, &var.secret).await {
                        Ok(value) => value,
                        Err(OneError::Invalid(why) | OneError::NotFound(why)) => {
                            return Ok(Err(format!(
                                "variables: the secret `{}` cannot be read: {why}",
                                var.name
                            )));
                        }
                        Err(e) => return Err(e),
                    };
                    out.secrets.insert(var.name, Sensitive::new(value.expose()));
                }
                continue;
            }
            let value = var.value.clone().unwrap_or_default();
            if var.source.scope != PREDEFINED {
                out.fingerprint_args.insert(var.name.clone(), value.clone());
            }
            out.args.insert(var.name, value);
        }
    }
    for (name, value) in build_args {
        if out.fingerprint_secrets.contains_key(name) {
            return Ok(Err(format!(
                "`{name}` is both a build argument of the build block and a build secret"
            )));
        }
        out.args.insert(name.clone(), value.clone());
        out.fingerprint_args.insert(name.clone(), value.clone());
    }
    Ok(Ok(out))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}
