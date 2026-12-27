//! What a connection sets up on a repository once a resource is bound to it (spec 029 / H08
//! decisions 8, 10, 13 and 21, plan §3): the **webhook** that tells One about pushes, tags and
//! pull requests, and the **clone credential** narrowed to that one repository.
//!
//! Both belong to the pair (connection, repository) and are shared by every binding on it. They
//! are set up by the durable program [`Install`] (`sources.hook_install`), started by the
//! bindings mirror in the binding's own transaction, and torn down by [`Remove`]
//! (`sources.hook_remove`) when the last binding on the pair goes. One program per pair runs at
//! a time (group `repo`, queued).
//!
//! - A host that delivers through an app installation needs no hook (`delivery = app`). A host
//!   with no hook API, or one that refuses (no Maintainer), leaves the binding to polling
//!   (`delivery = poll`) with the reason shown; nothing waits for a person, because polling
//!   already covers it.
//! - A host that can mint a per-repository clone credential (a GitLab deploy token) gets one,
//!   sealed here. Where it cannot, or refuses, clones use the connection's own credential and the
//!   binding says so (`clone_warning`).
//!
//! The hook's secret is generated here, sealed under the hook's id, and unsealed only to verify a
//! delivery ([`Registry`], the `SourceHooks` slot). No secret is part of a program's state.

use async_trait::async_trait;
use ever_one_core::{OneError, WorkspaceId};
use ever_one_programs::{Flow, OnConflict, Program, Spec, StepCx, StepError, StepResult};
use ever_one_vcs_api::{
    Credential, HookEvent, HookRef, HookRegistry, HookSpec, InstalledHook, KeyRef, RepoCredential,
    RepoRef, SourceCx, VcsProvider,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::{Arc, OnceLock};
use time::OffsetDateTime;

use crate::Deps;
use crate::connections;
use crate::store;

/// The events every host hook subscribes to.
const EVENTS: [HookEvent; 3] = [HookEvent::Push, HookEvent::Tag, HookEvent::PullRequest];
/// A clone credential is renewed when it has less than this left.
const RENEW_BEFORE: time::Duration = time::Duration::days(30);

/// The pair a program works on. Ids and names only: never a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RepoState {
    pub(crate) workspace: String,
    pub(crate) connection: String,
    pub(crate) host: String,
    pub(crate) owner: String,
    pub(crate) name: String,
}

impl RepoState {
    /// The program subject: one pair, whatever the spelling.
    pub(crate) fn subject(&self) -> String {
        format!("{}:{}", self.connection, self.repo_key())
    }

    pub(crate) fn repo_key(&self) -> String {
        repo_key(&self.owner, &self.name)
    }

    fn repo(&self) -> RepoRef {
        RepoRef {
            host: self.host.clone(),
            owner: self.owner.clone(),
            repo: self.name.clone(),
        }
    }

    fn workspace(&self) -> Result<WorkspaceId, StepError> {
        self.workspace
            .parse()
            .map_err(|_| StepError::permanent("the program's workspace is not a workspace id"))
    }
}

/// `lower(owner/name)`.
pub(crate) fn repo_key(owner: &str, name: &str) -> String {
    format!("{owner}/{name}").to_lowercase()
}

fn hook_aad(id: &str) -> String {
    format!("sources:hook:{id}")
}

fn clone_aad(connection: &str, repo_key: &str) -> String {
    format!("sources:clone:{connection}:{repo_key}")
}

/// The plugin's dependencies, set when it starts (definitions are listed before that).
pub(crate) type Started = Arc<OnceLock<Deps>>;

fn deps(started: &Started) -> Result<&Deps, StepError> {
    started
        .get()
        .ok_or_else(|| StepError::transient("the sources plugin is not started"))
}

const SPEC: Spec = Spec {
    group: Some("repo"),
    on_conflict: OnConflict::Queue,
    max_attempts: 6,
    hard_deadline: Some(std::time::Duration::from_secs(3600)),
    ..Spec::DEFAULT
};

/// `sources.hook_install`.
#[derive(Clone)]
pub(crate) struct Install(pub(crate) Started);

#[async_trait]
impl Program for Install {
    const KIND: &'static str = "sources.hook_install";
    type State = RepoState;

    fn spec(&self) -> Spec {
        SPEC
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RepoState) -> StepResult {
        let deps = deps(&self.0)?;
        match cx.label() {
            "start" => {
                install_hook(deps, cx, state).await?;
                Ok(Flow::next("clone"))
            }
            "clone" => {
                let warning = install_clone(deps, cx, state).await?;
                Flow::done(&json!({ "clone_warning": warning }))
            }
            other => Err(StepError::permanent(format!(
                "sources.hook_install has no step `{other}`"
            ))),
        }
    }
}

/// `sources.hook_remove`.
#[derive(Clone)]
pub(crate) struct Remove(pub(crate) Started);

#[async_trait]
impl Program for Remove {
    const KIND: &'static str = "sources.hook_remove";
    type State = RepoState;

    fn spec(&self) -> Spec {
        SPEC
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut RepoState) -> StepResult {
        let deps = deps(&self.0)?;
        match cx.label() {
            "start" => {
                let removed = remove(deps, cx, state).await?;
                Flow::done(&json!({ "removed": removed }))
            }
            other => Err(StepError::permanent(format!(
                "sources.hook_remove has no step `{other}`"
            ))),
        }
    }
}

/// The connection of a program's pair with its provider; `None` when it is gone (nothing to do).
async fn open(
    deps: &Deps,
    state: &RepoState,
) -> Result<
    Option<(
        store::Connection,
        Arc<dyn ever_one_vcs_api::VcsProvider>,
        ever_one_vcs_api::SourceCx,
    )>,
    StepError,
> {
    match connections::load(deps, state.workspace()?, &state.connection).await {
        Ok(loaded) => Ok(Some(loaded)),
        // Deleted, an unknown host, or a credential the host refused: nothing to set up; the
        // binding's health says why.
        Err(OneError::NotFound(_) | OneError::Invalid(_) | OneError::Conflict(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Installs the host webhook of the pair, or records why there is none.
#[allow(
    clippy::too_many_lines,
    reason = "one linear set-up: reserve the hook, install it, record what the host said"
)]
async fn install_hook(
    deps: &Deps,
    cx: &mut StepCx<'_>,
    state: &RepoState,
) -> Result<(), StepError> {
    let Some((row, provider, scx)) = open(deps, state).await? else {
        return Ok(());
    };
    let existing = {
        let mut conn = deps.pool.acquire().await?;
        store::hook_for_repo(&mut conn, &state.connection, &state.owner, &state.name).await?
    };
    if existing.as_ref().is_some_and(|h| h.state == "installed") {
        let tx = cx.tx().await?;
        store::set_delivery(
            tx,
            &state.connection,
            &state.owner,
            &state.name,
            "webhook",
            None,
        )
        .await?;
        return Ok(());
    }
    // The id and the secret outlive a failed attempt (written outside the step's transaction), so
    // a retry updates the same hook on the host instead of adding a second one.
    let (id, secret) = if let Some(hook) = existing {
        let secret = hook
            .secret_sealed
            .as_deref()
            .and_then(|sealed| deps.sealer.open_str(sealed, &hook_aad(&hook.id)).ok())
            .ok_or_else(|| StepError::permanent("a hook's secret does not open"))?;
        (hook.id, secret)
    } else {
        let id = ever_one_resources_api::ids::new_id("hk");
        let secret = crate::webhooks::new_secret();
        let sealed = deps
            .sealer
            .seal_str(&secret, &hook_aad(&id))
            .map_err(|e| StepError::permanent(e.to_string()))?;
        let mut conn = deps.pool.acquire().await?;
        store::insert_hook(
            &mut conn,
            &store::NewHook {
                id: &id,
                workspace_id: &state.workspace,
                connection_id: &state.connection,
                host: &state.host,
                repo_owner: &state.owner,
                repo_name: &state.name,
                secret_sealed: &sealed,
            },
        )
        .await?;
        (id, secret)
    };
    let spec = HookSpec {
        id: id.clone(),
        secret,
        events: EVENTS.to_vec(),
    };
    let installed = provider.install_webhook(&scx, &state.repo(), &spec).await;
    // The repository's stable id rides on the hook, so a delivery for another project is
    // refused. Host calls end here: the writes below share the step's transaction.
    let external_id = if installed.is_ok() {
        provider
            .repo_info(&scx, &state.repo())
            .await
            .ok()
            .flatten()
            .and_then(|info| info.external_id)
    } else {
        None
    };
    let tx = cx.tx().await?;
    match installed {
        Ok(hook) => {
            store::set_hook_installed(tx, &id, &hook, external_id.as_deref()).await?;
            store::set_delivery(
                tx,
                &state.connection,
                &state.owner,
                &state.name,
                "webhook",
                None,
            )
            .await?;
        }
        // This host has no hook to install: an app installation delivers by itself, anything
        // else is polled.
        Err(OneError::NotConfigured(_)) => {
            store::delete_hook(tx, &id).await?;
            let delivery = if row.kind == "installation" {
                "app"
            } else {
                "poll"
            };
            store::set_delivery(
                tx,
                &state.connection,
                &state.owner,
                &state.name,
                delivery,
                None,
            )
            .await?;
        }
        Err(OneError::Forbidden(why) | OneError::NotFound(why)) => {
            let reason = format!("no webhook: {why}");
            store::set_hook_refused(tx, &id, &reason).await?;
            store::set_delivery(
                tx,
                &state.connection,
                &state.owner,
                &state.name,
                "poll",
                Some(&reason),
            )
            .await?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// Provisions the pair's clone credential where the host has one; the warning to show otherwise.
async fn install_clone(
    deps: &Deps,
    cx: &mut StepCx<'_>,
    state: &RepoState,
) -> Result<Option<String>, StepError> {
    let Some((row, provider, scx)) = open(deps, state).await? else {
        return Ok(None);
    };
    let key = state.repo_key();
    let existing = {
        let mut conn = deps.pool.acquire().await?;
        store::clone_secret(&mut conn, &state.connection, &key).await?
    };
    let fresh = existing.as_ref().is_some_and(|c| {
        c.expires_at
            .is_none_or(|at| at > OffsetDateTime::now_utc() + RENEW_BEFORE)
    });
    let own_credential = matches!(row.kind.as_str(), "token" | "basic");
    let warning = if fresh {
        None
    } else {
        let name = format!("ever-one {}", state.connection);
        // A deploy token where the host makes one (decision 8), else a deploy key (decision 13).
        let made = match provider
            .provision_clone_token(&scx, &state.repo(), &name)
            .await
        {
            Ok(Some(made)) => Ok(Some(("deploy_token", made))),
            Ok(None) => deploy_key(deps, provider.as_ref(), &scx, &state.repo())
                .await
                .map(|made| made.map(|m| ("deploy_key", m))),
            Err(e) => Err(e),
        };
        match made {
            Ok(Some((kind, made))) => {
                let plain = serde_json::to_string(&made.credential)
                    .map_err(|e| StepError::permanent(e.to_string()))?;
                let sealed = deps
                    .sealer
                    .seal_str(&plain, &clone_aad(&state.connection, &key))
                    .map_err(|e| StepError::permanent(e.to_string()))?;
                let tx = cx.tx().await?;
                store::put_clone_secret(
                    tx,
                    &state.connection,
                    &key,
                    kind,
                    &sealed,
                    made.external_id.as_deref(),
                    made.expires_at,
                )
                .await?;
                // The one it replaces is revoked on the host; a failure leaves it to expire.
                if let Some(old) = existing
                    && let Some(id) = old.external_id.as_deref()
                {
                    let _ = forget(provider.as_ref(), &scx, &state.repo(), &old.kind, id).await;
                }
                None
            }
            Ok(None) if own_credential => Some(
                "clones use the connection's own credential: this host cannot narrow it to the one repository"
                    .to_owned(),
            ),
            Ok(None) => None,
            Err(OneError::Forbidden(why)) => Some(format!(
                "no deploy token or key ({why}): clones use the connection's own credential"
            )),
            Err(e) => return Err(e.into()),
        }
    };
    let tx = cx.tx().await?;
    store::set_clone_warning(
        tx,
        &state.connection,
        &state.owner,
        &state.name,
        warning.as_deref(),
    )
    .await?;
    Ok(warning)
}

/// Decision 13: a read-only deploy key for the one repository, made by the generic Git provider
/// (the platform's one SSH stack) and added through the host's API. `None` when the host cannot
/// clone with one (no such API, no known SSH host key) or no generic Git provider runs here.
async fn deploy_key(
    deps: &Deps,
    provider: &dyn VcsProvider,
    scx: &SourceCx,
    repo: &RepoRef,
) -> Result<Option<RepoCredential>, OneError> {
    let Some(keys) = deps.vcs.get("git") else {
        return Ok(None);
    };
    let comment = format!("ever-one {} {}", scx.connection, repo.full_name());
    let made = match keys.new_ssh_key(&comment).await {
        Ok(made) => made,
        Err(OneError::NotConfigured(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let Credential::SshKey { public, .. } = &made else {
        return Ok(None);
    };
    match provider.add_deploy_key(scx, repo, public, true).await {
        Ok(key) => Ok(Some(RepoCredential {
            credential: made,
            external_id: key.external_id,
            expires_at: None,
        })),
        Err(OneError::NotConfigured(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Revokes a clone credential this plugin made on the host: a deploy token or a deploy key.
async fn forget(
    provider: &dyn VcsProvider,
    scx: &SourceCx,
    repo: &RepoRef,
    kind: &str,
    external_id: &str,
) -> Result<(), OneError> {
    if kind == "deploy_key" {
        let key = KeyRef {
            external_id: Some(external_id.to_owned()),
            fingerprint: String::new(),
        };
        provider.remove_deploy_key(scx, repo, &key).await
    } else {
        provider.revoke_clone_token(scx, repo, external_id).await
    }
}

/// Removes the pair's hook and clone credential once no binding uses the pair; whether it did.
async fn remove(deps: &Deps, cx: &mut StepCx<'_>, state: &RepoState) -> Result<bool, StepError> {
    let key = state.repo_key();
    let (used, hook, secret) = {
        let mut conn = deps.pool.acquire().await?;
        (
            store::bindings_on_repo(&mut conn, &state.connection, &state.owner, &state.name)
                .await?,
            store::hook_for_repo(&mut conn, &state.connection, &state.owner, &state.name).await?,
            store::clone_secret(&mut conn, &state.connection, &key).await?,
        )
    };
    if used > 0 || (hook.is_none() && secret.is_none()) {
        return Ok(false);
    }
    // The host first (a transient failure retries the step with the rows still here).
    if let Some((_, provider, scx)) = open(deps, state).await? {
        if let Some(external_id) = hook.as_ref().and_then(|h| h.external_hook_id.clone()) {
            let installed = HookRef {
                external_id,
                url: hook
                    .as_ref()
                    .and_then(|h| h.url.clone())
                    .unwrap_or_default(),
            };
            match provider
                .remove_webhook(&scx, &state.repo(), &installed)
                .await
            {
                Ok(()) | Err(OneError::Forbidden(_) | OneError::NotFound(_)) => {}
                Err(e) if e.is_retryable() => return Err(e.into()),
                Err(_) => {}
            }
        }
        if let Some((kind, external_id)) = secret
            .as_ref()
            .and_then(|c| Some((c.kind.as_str(), c.external_id.as_deref()?)))
        {
            match forget(provider.as_ref(), &scx, &state.repo(), kind, external_id).await {
                Ok(()) | Err(OneError::Forbidden(_) | OneError::NotFound(_)) => {}
                Err(e) if e.is_retryable() => return Err(e.into()),
                Err(_) => {}
            }
        }
    }
    let tx = cx.tx().await?;
    if let Some(hook) = hook {
        store::delete_hook(tx, &hook.id).await?;
    }
    store::delete_clone_secret(tx, &state.connection, &key).await?;
    Ok(true)
}

async fn start<P: Program<State = RepoState>>(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    state: &RepoState,
) -> Result<(), OneError> {
    let Some(programs) = &deps.programs else {
        return Ok(());
    };
    let workspace = state
        .workspace
        .parse()
        .map_err(|_| OneError::internal("a binding row's workspace is not a workspace id"))?;
    programs
        .start::<P>(
            tx,
            Some(&state.subject()),
            state,
            ever_one_programs::StartOptions {
                workspace: Some(workspace),
                created_by: Some("system".into()),
                on_conflict: None,
            },
        )
        .await
        .map(|_| ())
}

/// Starts [`Install`] for a pair, in the transaction that wrote its binding.
pub(crate) async fn start_install(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    state: &RepoState,
) -> Result<(), OneError> {
    start::<Install>(deps, tx, state).await
}

/// Starts [`Remove`] for a pair a binding left, in the transaction that removed or moved it.
pub(crate) async fn start_remove(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    state: &RepoState,
) -> Result<(), OneError> {
    start::<Remove>(deps, tx, state).await
}

/// The pair of a stored binding.
pub(crate) fn pair_of(b: &store::Binding) -> RepoState {
    RepoState {
        workspace: b.workspace_id.clone(),
        connection: b.connection_id.clone(),
        host: b.host.clone(),
        owner: b.repo_owner.clone(),
        name: b.repo_name.clone(),
    }
}

/// The credential provisioned for clones of one repository through a connection, opened.
pub(crate) async fn repo_credential(
    deps: &Deps,
    connection: &str,
    owner: &str,
    name: &str,
) -> Result<Option<Credential>, OneError> {
    let key = repo_key(owner, name);
    let stored = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::clone_secret(&mut conn, connection, &key).await?
    };
    let Some(stored) = stored else {
        return Ok(None);
    };
    if stored
        .expires_at
        .is_some_and(|at| at <= OffsetDateTime::now_utc())
    {
        return Ok(None);
    }
    let plain = deps
        .sealer
        .open_str(&stored.secret_sealed, &clone_aad(connection, &key))
        .map_err(|_| OneError::internal("a clone credential does not open with this key ring"))?;
    serde_json::from_str(&plain)
        .map(Some)
        .map_err(|_| OneError::internal("a clone credential is malformed"))
}

/// The `SourceHooks` registry: how a provider's hook route verifies a delivery of a webhook a
/// connection installed.
pub(crate) struct Registry(pub(crate) Deps);

#[async_trait]
impl HookRegistry for Registry {
    async fn find(&self, host: &str, hook_id: &str) -> Result<Option<InstalledHook>, OneError> {
        // A workspace's own App: its webhooks are verified with its own secret (decision 7).
        if hook_id.starts_with(crate::apps::PREFIX) {
            return crate::apps::hook(&self.0, host, hook_id).await;
        }
        let hook = {
            let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
            store::hook_by_id(&mut conn, host, hook_id).await?
        };
        let Some(hook) = hook.filter(|h| h.state == "installed") else {
            return Ok(None);
        };
        let (Some(sealed), Ok(workspace)) =
            (hook.secret_sealed.as_deref(), hook.workspace_id.parse())
        else {
            return Ok(None);
        };
        let Ok(secret) = self.0.sealer.open_str(sealed, &hook_aad(&hook.id)) else {
            tracing::error!(hook = %hook.id, "sources: a hook's secret does not open");
            return Ok(None);
        };
        Ok(Some(InstalledHook {
            workspace,
            connection: hook.connection_id.unwrap_or_default(),
            repository: format!(
                "{}/{}",
                hook.repo_owner.unwrap_or_default(),
                hook.repo_name.unwrap_or_default()
            ),
            repo_external_id: hook.repo_external_id,
            secret,
        }))
    }

    async fn delivered(&self, host: &str, hook_id: &str, verified: bool) -> Result<(), OneError> {
        // An App's webhook is not a repository's: nothing falls back to polling for it.
        if hook_id.starts_with(crate::apps::PREFIX) {
            return Ok(());
        }
        let mut conn = self.0.pool.acquire().await.map_err(store::pg)?;
        store::hook_delivered(&mut conn, host, hook_id, verified).await
    }
}

#[cfg(test)]
mod tests {
    use super::RepoState;

    #[test]
    fn a_pair_is_one_subject_whatever_the_spelling() {
        let state = |owner: &str, name: &str| RepoState {
            workspace: "ws".into(),
            connection: "con_1".into(),
            host: "gitlab".into(),
            owner: owner.into(),
            name: name.into(),
        };
        assert_eq!(
            state("Acme/Platform", "Shop").subject(),
            state("acme/platform", "shop").subject()
        );
        assert_eq!(state("acme", "shop").subject(), "con_1:acme/shop");
        // Nothing secret is part of the state.
        let json = serde_json::to_value(state("acme", "shop")).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 5);
    }
}
