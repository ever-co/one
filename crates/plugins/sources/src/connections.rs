//! Connections (spec 029 / H08 decisions 3–4): a workspace's links to Git hosts. The credential is
//! sealed with the installation's key ring under associated data bound to the row
//! (`sources:connection:<id>`), never returned by any surface, and handed to providers only inside
//! a [`SourceCx`]. Linking needs proof from the host ([`VcsProvider::verify_link`]).

use ever_one_core::{AccountId, OneError, WorkspaceId};
use ever_one_vcs_api::{AppKey, Credential, LinkProof, RepoRef, SourceCx, VcsProvider};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

use crate::Deps;
use crate::ops::{Actor, audit, publish, rfc3339_now};
use crate::request_keys::Claim;
use crate::store::{self, Connection, NewConnection};

/// The associated data a connection's credential is sealed under.
pub(crate) fn aad(id: &str) -> String {
    format!("sources:connection:{id}")
}

/// Seals a credential for the row `id` (`None` for a public connection: nothing to keep).
pub(crate) fn seal(
    deps: &Deps,
    id: &str,
    credential: &Credential,
) -> Result<Option<String>, OneError> {
    if *credential == Credential::None {
        return Ok(None);
    }
    let plain = serde_json::to_string(credential).map_err(OneError::internal)?;
    deps.sealer
        .seal_str(&plain, &aad(id))
        .map(Some)
        .map_err(OneError::internal)
}

/// Opens a connection's credential.
pub(crate) fn open(deps: &Deps, row: &Connection) -> Result<Credential, OneError> {
    let Some(sealed) = row.credential_sealed.as_deref() else {
        return Ok(Credential::None);
    };
    let plain = deps.sealer.open_str(sealed, &aad(&row.id)).map_err(|_| {
        OneError::internal("a connection's credential does not open with this key ring")
    })?;
    serde_json::from_str(&plain)
        .map_err(|_| OneError::internal("a connection's credential is malformed"))
}

/// The workspace App a connection's installation belongs to, its key opened (decision 7).
fn app_key(deps: &Deps, row: &Connection) -> Result<Option<AppKey>, OneError> {
    let Some(id) = row.app_id.as_deref() else {
        return Ok(None);
    };
    let stored = row.app.as_ref().ok_or_else(|| {
        OneError::Conflict(format!(
            "needs-reconnect: the App of `{}` was removed; link the installation again",
            row.label
        ))
    })?;
    let private_key = deps
        .sealer
        .open_str(
            &stored.private_key_sealed,
            &crate::apps::aad(id, "private_key"),
        )
        .map_err(|_| OneError::internal("an App's private key does not open with this key ring"))?;
    Ok(Some(AppKey {
        id: id.to_owned(),
        app_id: stored.external_id.clone(),
        private_key,
        api_base: stored.api_base.clone(),
        web_base: stored.web_base.clone(),
    }))
}

/// The context every provider call through `row` carries.
pub(crate) fn cx(deps: &Deps, row: &Connection) -> Result<SourceCx, OneError> {
    let workspace: WorkspaceId = row
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a connection row's workspace is not a workspace id"))?;
    Ok(SourceCx {
        workspace,
        connection: row.id.clone(),
        credential: open(deps, row)?,
        base_url: row.base_url.clone(),
        internal_url: row.internal_url.clone(),
        // The pinned key's line (builders get it as `known_hosts`), else its fingerprint.
        host_key: row
            .host_key
            .clone()
            .or_else(|| row.host_key_fingerprint.clone()),
        repo_credential: None,
        app: app_key(deps, row)?,
    })
}

/// The refusal of a connection whose server's host key changed (decision 12).
fn host_key_refused(row: &Connection) -> OneError {
    OneError::Conflict(format!(
        "host-key-changed: the server of `{}` presented another host key than the pinned {}; a person who checked the new one with the server's administrator accepts it (sources.accept_host_key)",
        row.label,
        row.host_key_fingerprint.as_deref().unwrap_or("one")
    ))
}

/// Marks a connection `host_key_changed` when `error` says its server presented another key;
/// the error is handed back either way.
pub(crate) async fn noted(deps: &Deps, connection: &str, error: OneError) -> OneError {
    if matches!(&error, OneError::Conflict(why) if why.starts_with("host-key-changed"))
        && let Ok(mut conn) = deps.pool.acquire().await
    {
        let _ = store::set_connection_status(&mut conn, connection, "host_key_changed").await;
    }
    error
}

/// The provider of a host, or why there is none.
pub(crate) fn provider(deps: &Deps, host: &str) -> Result<Arc<dyn VcsProvider>, OneError> {
    deps.vcs.get(host).ok_or_else(|| {
        let known: Vec<String> = deps.vcs.list().into_iter().map(|(id, _)| id).collect();
        OneError::invalid(format!(
            "unknown-host: no Git host `{host}` is configured here (configured: {})",
            if known.is_empty() {
                "none".into()
            } else {
                known.join(", ")
            }
        ))
    })
}

/// A connection of the actor's workspace with its provider and context.
pub(crate) async fn load(
    deps: &Deps,
    workspace: WorkspaceId,
    id: &str,
) -> Result<(Connection, Arc<dyn VcsProvider>, SourceCx), OneError> {
    let row = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::connection_by_id(&mut conn, workspace, id, false).await?
    }
    .ok_or_else(|| OneError::not_found("connection"))?;
    // A changed host key refuses everything until a person accepts it (A-H08-7).
    if row.status == "host_key_changed" {
        return Err(host_key_refused(&row));
    }
    if row.kind == "oauth_app" && row.status == "needs_reconnect" {
        return Err(OneError::Conflict(format!(
            "needs-reconnect: a person authorizes the OAuth application of `{}` (sources.authorize)",
            row.label
        )));
    }
    let provider = provider(deps, &row.host)?;
    let mut cx = cx(deps, &row)?;
    // Decision 3: providers are stateless for connections; a credential they renew is stored here.
    match provider.refresh(&cx).await {
        Ok(Some(renewed)) => {
            let sealed = seal(deps, &row.id, &renewed)?;
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            if let Some(sealed) = sealed {
                store::set_connection_credential(&mut conn, &row.id, &sealed).await?;
            }
            cx.credential = renewed;
        }
        Ok(None) => {}
        Err(OneError::Forbidden(why)) => {
            let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
            // Another call may have renewed it first (its refresh token is spent then): use the
            // credential it stored.
            if let Some(now) = store::connection_by_id(&mut conn, workspace, id, false).await?
                && now.credential_sealed != row.credential_sealed
                && now.status != "needs_reconnect"
            {
                drop(conn);
                let stored = self::cx(deps, &now)?;
                return Ok((now, provider, stored));
            }
            store::set_connection_status(&mut conn, &row.id, "needs_reconnect").await?;
            return Err(OneError::Conflict(format!("needs-reconnect: {why}")));
        }
        Err(e) => return Err(e),
    }
    Ok((row, provider, cx))
}

/// What `sources.connect` takes.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConnectInput {
    /// Makes the call happen once (spec 083): the same key in the workspace answers the
    /// connection it made, for 30 days.
    #[serde(default)]
    pub(crate) request_key: Option<String>,
    pub(crate) host: String,
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) label: Option<String>,
    #[serde(default)]
    pub(crate) installation: Option<String>,
    #[serde(default)]
    pub(crate) token: Option<String>,
    #[serde(default)]
    pub(crate) user: Option<String>,
    #[serde(default)]
    pub(crate) password: Option<String>,
    #[serde(default)]
    pub(crate) base_url: Option<String>,
    #[serde(default)]
    pub(crate) internal_url: Option<String>,
    /// The server's expected host key (`SHA256:…` or an OpenSSH line), for an `ssh_key`
    /// connection a person checked before the first contact.
    #[serde(default)]
    pub(crate) host_key: Option<String>,
    /// The OAuth application's client id (`oauth_app`, decision 10).
    #[serde(default)]
    pub(crate) client_id: Option<String>,
    /// Its client secret; stored sealed, never shown again.
    #[serde(default)]
    pub(crate) client_secret: Option<String>,
    /// The workspace's own App the installation belongs to (`happ_…`, decision 7).
    #[serde(default)]
    pub(crate) app: Option<String>,
}

fn given(value: Option<String>, field: &str) -> Result<String, OneError> {
    value
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| OneError::invalid(format!("`{field}` is required for this kind")))
}

/// Refuses the fields that do not belong to a connection of `kind`.
fn extra_refused(kind: &str, fields: &[(&str, bool)]) -> Result<(), OneError> {
    for (name, present) in fields {
        if *present {
            return Err(OneError::invalid(format!(
                "`{name}` does not belong to a `{kind}` connection"
            )));
        }
    }
    Ok(())
}

fn credential_of(input: &ConnectInput) -> Result<Credential, OneError> {
    let refuse_extra =
        |fields: &[(&str, bool)]| -> Result<(), OneError> { extra_refused(&input.kind, fields) };
    if input.kind != "oauth_app" {
        refuse_extra(&[
            ("client_id", input.client_id.is_some()),
            ("client_secret", input.client_secret.is_some()),
        ])?;
    }
    match input.kind.as_str() {
        "installation" => {
            refuse_extra(&[
                ("token", input.token.is_some()),
                ("password", input.password.is_some()),
            ])?;
            Ok(Credential::Installation {
                id: given(input.installation.clone(), "installation")?,
            })
        }
        "token" => {
            refuse_extra(&[
                ("installation", input.installation.is_some()),
                ("password", input.password.is_some()),
            ])?;
            Ok(Credential::Token {
                value: given(input.token.clone(), "token")?,
                refresh: None,
                expires_at: None,
                user: input.user.clone().filter(|u| !u.trim().is_empty()),
            })
        }
        "basic" => {
            refuse_extra(&[
                ("installation", input.installation.is_some()),
                ("token", input.token.is_some()),
            ])?;
            Ok(Credential::Basic {
                user: given(input.user.clone(), "user")?,
                password: given(input.password.clone(), "password")?,
            })
        }
        "none" => {
            refuse_extra(&[
                ("installation", input.installation.is_some()),
                ("token", input.token.is_some()),
                ("user", input.user.is_some()),
                ("password", input.password.is_some()),
            ])?;
            Ok(Credential::None)
        }
        "oauth_app" => {
            refuse_extra(&[
                ("installation", input.installation.is_some()),
                ("token", input.token.is_some()),
                ("user", input.user.is_some()),
                ("password", input.password.is_some()),
            ])?;
            Ok(Credential::OauthApp {
                client_id: given(input.client_id.clone(), "client_id")?,
                client_secret: given(input.client_secret.clone(), "client_secret")?,
                grant: None,
            })
        }
        // Generated by the host's provider when the connection is linked.
        "ssh_key" => Err(OneError::internal(
            "an ssh_key credential is generated, not given",
        )),
        other => Err(OneError::invalid(format!(
            "unknown-kind: `{other}` (installation, token, basic, ssh_key, oauth_app, none)"
        ))),
    }
}

fn url_field(value: Option<&String>, field: &str) -> Result<Option<String>, OneError> {
    let Some(v) = value.map(|v| v.trim()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if !(v.starts_with("https://") || v.starts_with("http://"))
        || v.len() > 300
        || v.contains(char::is_whitespace)
    {
        return Err(OneError::invalid(format!("`{field}` is an http(s) URL")));
    }
    Ok(Some(v.trim_end_matches('/').to_owned()))
}

/// The fields of [`ConnectInput`] whose values never reach a request key's fingerprint.
const SECRET_FIELDS: &[&str] = &["token", "password", "client_secret"];

/// The connection a live request key of this caller made for this request (spec 083); a key
/// whose connection is gone is refused rather than reused, and one the caller used for another
/// request is `request-key-mismatch`. Another caller's key of the same
/// name is theirs.
async fn keyed(deps: &Deps, actor: &Actor, claim: &Claim) -> Result<Option<Connection>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    let Some(id) = crate::request_keys::find(&mut conn, actor.workspace, claim).await? else {
        return Ok(None);
    };
    store::connection_by_id(&mut conn, actor.workspace, &id, false)
        .await?
        .map(Some)
        .ok_or_else(|| {
            OneError::Conflict(
                "request-key-used: the connection this key made is gone; use another key".into(),
            )
        })
}

/// Links a connection after the host proved it (decision 4).
pub(crate) async fn connect(
    deps: &Deps,
    actor: &Actor,
    input: ConnectInput,
) -> Result<Connection, OneError> {
    linked(deps, actor, input, false).await.map(|(row, _)| row)
}

/// The workspace's public connection of `host` (kind `none`, no credential), made when it has
/// none: what a deploy of a public repository needs, so it takes
/// `sources:write`, not the `sources:manage` a credential does. `true` when the workspace had one
/// already (its `ok` one, oldest first), which is answered instead: of two calls at once (two
/// flows planned together), the second waits for the first and answers its connection.
///
/// # Errors
/// As [`connect`].
pub(crate) async fn connect_public(
    deps: &Deps,
    actor: &Actor,
    host: &str,
    request_key: Option<String>,
) -> Result<(Connection, bool), OneError> {
    linked(
        deps,
        actor,
        ConnectInput {
            request_key,
            host: host.to_owned(),
            kind: "none".to_owned(),
            ..ConnectInput::default()
        },
        true,
    )
    .await
}

/// [`connect`], or with `public` [`connect_public`]: the connection and whether it was there.
#[allow(
    clippy::too_many_lines,
    reason = "the key, the proof, the credential and the row: one link, in order"
)]
async fn linked(
    deps: &Deps,
    actor: &Actor,
    input: ConnectInput,
    public: bool,
) -> Result<(Connection, bool), OneError> {
    let account: AccountId = actor.account()?;
    let claim = Claim::of(
        input.request_key.as_deref(),
        &actor.principal,
        if public {
            "sources.connect_public"
        } else {
            "sources.connect"
        },
        &serde_json::to_value(&input).map_err(OneError::internal)?,
        SECRET_FIELDS,
    )?;
    if let Some(claim) = &claim
        && let Some(made) = keyed(deps, actor, claim).await?
    {
        return Ok((made, false));
    }
    let provider = provider(deps, input.host.trim())?;
    let id = ever_one_resources_api::ids::new_id("con");
    let ssh = input.kind == "ssh_key";
    let credential = credential_for(provider.as_ref(), &input, &id).await?;
    let base_url = if ssh {
        ssh_field(input.base_url.as_ref())?
    } else {
        url_field(input.base_url.as_ref(), "base_url")?
    };
    let internal_url = url_field(input.internal_url.as_ref(), "internal_url")?;
    let app = app_of(deps, actor.workspace, &input, provider.id()).await?;
    let cx = SourceCx {
        workspace: actor.workspace,
        connection: id.clone(),
        credential: credential.clone(),
        base_url: base_url.clone(),
        internal_url: internal_url.clone(),
        host_key: given_host_key(&input),
        repo_credential: None,
        app: app.clone(),
    };
    let oauth = matches!(credential, Credential::OauthApp { .. });
    // The proof is a host call: no transaction is open while it runs.
    let proof = if oauth {
        pending_application(deps, provider.as_ref(), &cx)?
    } else {
        proved(provider.as_ref(), account, &cx).await?
    };
    let label = input
        .label
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| proof.label.clone());
    let label: String = label.chars().take(200).collect();
    let sealed = seal(deps, &id, &credential)?;
    let public_key = match &credential {
        Credential::SshKey { public, .. } => Some(public.clone()),
        _ => None,
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    // The key before the row: a concurrent call with the same key waits
    // here, then answers this connection.
    if let Some(claim) = &claim
        && !crate::request_keys::claim(&mut tx, actor.workspace, claim).await?
    {
        drop(tx);
        let made = keyed(deps, actor, claim)
            .await?
            .ok_or_else(|| OneError::internal("a request key vanished"))?;
        return Ok((made, false));
    }
    if public {
        // One public connection of a host per workspace: calls at once take turns here.
        store::lock_public(&mut tx, actor.workspace, provider.id()).await?;
        if let Some(there) =
            store::public_connection(&mut tx, actor.workspace, provider.id()).await?
        {
            // Nothing is written: the key stays free, and a call again answers it the same way.
            drop(tx);
            return Ok((there, true));
        }
    }
    let row = store::insert_connection(
        &mut tx,
        &NewConnection {
            id: &id,
            workspace: actor.workspace,
            host: provider.id(),
            kind: credential.kind(),
            label: &label,
            external_ref: proof.external_ref.as_deref(),
            login: proof.login.as_deref(),
            base_url: base_url.as_deref(),
            internal_url: internal_url.as_deref(),
            credential_sealed: sealed.as_deref(),
            host_key: proof
                .host_key
                .as_ref()
                .map(|k| (k.key.as_str(), k.fingerprint.as_str())),
            public_key: public_key.as_deref(),
            created_by: &account.to_string(),
            app_id: app.as_ref().map(|a| a.id.as_str()),
        },
    )
    .await?
    .ok_or_else(|| {
        OneError::Conflict(format!(
            "already-linked: this workspace already has a {} connection for {}",
            provider.label(),
            proof.external_ref.as_deref().unwrap_or("it")
        ))
    })?;
    if let Some(claim) = &claim {
        crate::request_keys::fill(&mut tx, actor.workspace, claim, &row.id).await?;
    }
    let mut row = row;
    if oauth {
        // Decision 10: proved once a person authorizes the application (`sources.authorize`).
        store::set_connection_status(&mut tx, &row.id, "needs_reconnect").await?;
        "needs_reconnect".clone_into(&mut row.status);
    }
    publish(
        &mut tx,
        actor.workspace,
        "connection.created",
        connection_event(&row),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.connect",
        &row.id,
        json!({ "host": row.host, "kind": row.kind, "external_ref": row.external_ref,
                "login": row.login, "host_key": row.host_key_fingerprint }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok((row, false))
}

/// The host's proof of a link (decision 4); a refusal is `link-refused`.
async fn proved(
    provider: &dyn VcsProvider,
    account: AccountId,
    cx: &SourceCx,
) -> Result<LinkProof, OneError> {
    provider
        .verify_link(account, cx)
        .await
        .map_err(|e| match e {
            OneError::Forbidden(why) => OneError::forbidden(format!("link-refused: {why}")),
            other => other,
        })
}

/// The server host key a person gave when linking, if any.
fn given_host_key(input: &ConnectInput) -> Option<String> {
    input
        .host_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
}

/// The workspace App an `installation` connection goes through (decision 7), when one is named.
async fn app_of(
    deps: &Deps,
    workspace: ever_one_core::WorkspaceId,
    input: &ConnectInput,
    host: &str,
) -> Result<Option<AppKey>, OneError> {
    let Some(id) = input
        .app
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty())
    else {
        return Ok(None);
    };
    if input.kind != "installation" {
        return Err(OneError::invalid(format!(
            "`app` does not belong to a `{}` connection",
            input.kind
        )));
    }
    crate::apps::key(deps, workspace, id, host).await.map(Some)
}

/// What an `oauth_app` connection is before a person authorizes it: the host must have the flow.
fn pending_application(
    deps: &Deps,
    provider: &dyn VcsProvider,
    cx: &SourceCx,
) -> Result<LinkProof, OneError> {
    let supported = provider
        .oauth_authorize_url(cx, &crate::oauth::redirect_uri(deps), "-", "-")?
        .is_some();
    if !supported {
        return Err(OneError::invalid(format!(
            "unsupported-kind: {} has no OAuth application flow",
            provider.label()
        )));
    }
    let instance = cx
        .base_url
        .as_deref()
        .and_then(|b| url::Url::parse(b).ok())
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| provider.label().to_owned());
    Ok(LinkProof {
        label: format!("OAuth application on {instance}"),
        external_ref: None,
        login: None,
        host_key: None,
    })
}

/// Completes `sources.authorize` (decision 10): exchanges the host's code for the application's
/// grant, proves it (decision 4) and makes it the connection's credential.
pub(crate) async fn authorized(
    deps: &Deps,
    actor: &Actor,
    id: &str,
    code: &str,
    verifier: &str,
) -> Result<Connection, OneError> {
    let account: AccountId = actor.account()?;
    let row = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::connection_by_id(&mut conn, actor.workspace, id, false).await?
    }
    .ok_or_else(|| OneError::not_found("connection"))?;
    if row.kind != "oauth_app" {
        return Err(OneError::invalid(format!(
            "unsupported-kind: only an oauth_app connection is authorized, not `{}`",
            row.kind
        )));
    }
    let provider = provider(deps, &row.host)?;
    let mut cx = cx(deps, &row)?;
    // Host calls: no transaction is open while they run.
    cx.credential = provider
        .oauth_exchange(&cx, code, verifier, &crate::oauth::redirect_uri(deps))
        .await?;
    let proof = proved(provider.as_ref(), account, &cx).await?;
    let sealed = seal(deps, &row.id, &cx.credential)?
        .ok_or_else(|| OneError::internal("an OAuth grant seals to something"))?;
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let updated = store::authorized(&mut tx, &row.id, &sealed, proof.login.as_deref())
        .await?
        .ok_or_else(|| OneError::not_found("connection"))?;
    publish(
        &mut tx,
        actor.workspace,
        "connection.updated",
        connection_event(&updated),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.authorize",
        &updated.id,
        json!({ "host": updated.host, "login": updated.login }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(updated)
}

/// The credential a new connection holds: given, or (`ssh_key`) a key the host's provider makes
/// (decision 13: the platform makes the key; the person adds its public half).
async fn credential_for(
    provider: &dyn VcsProvider,
    input: &ConnectInput,
    id: &str,
) -> Result<Credential, OneError> {
    if input.kind != "ssh_key" {
        return credential_of(input);
    }
    extra_refused(
        &input.kind,
        &[
            ("installation", input.installation.is_some()),
            ("token", input.token.is_some()),
            ("user", input.user.is_some()),
            ("password", input.password.is_some()),
        ],
    )?;
    provider
        .new_ssh_key(&format!("ever-one {id}"))
        .await
        .map_err(|e| match e {
            OneError::NotConfigured(_) => OneError::invalid(format!(
                "unsupported-kind: {} is not reached over SSH",
                provider.label()
            )),
            other => other,
        })
}

/// An SSH server's address as a connection names it (`ssh://user@host…`, `user@host:path`); the
/// provider parses it.
fn ssh_field(value: Option<&String>) -> Result<Option<String>, OneError> {
    let v = value
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            OneError::invalid(
                "an ssh_key connection names its server: `base_url` is `ssh://user@host[:port]`",
            )
        })?;
    if v.len() > 300 || v.contains(char::is_whitespace) || !v.contains('@') {
        return Err(OneError::invalid(
            "invalid-address: `base_url` is `ssh://user@host[:port][/path]` or `user@host[:path]`",
        ));
    }
    Ok(Some(v.trim_end_matches('/').to_owned()))
}

/// `sources.accept_host_key`: pins the host key a connection's server presents now, once a
/// person has checked its fingerprint with the server's administrator (decision 12, audited).
pub(crate) async fn accept_host_key(
    deps: &Deps,
    actor: &Actor,
    id: &str,
    fingerprint: &str,
) -> Result<Connection, OneError> {
    let account: AccountId = actor.account()?;
    let row = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        store::connection_by_id(&mut conn, actor.workspace, id, false).await?
    }
    .ok_or_else(|| OneError::not_found("connection"))?;
    let fingerprint = fingerprint.trim();
    if !fingerprint.starts_with("SHA256:") || fingerprint.len() > 100 {
        return Err(OneError::invalid(
            "invalid-host-key: give the fingerprint you checked, as `SHA256:…`",
        ));
    }
    let provider = provider(deps, &row.host)?;
    let mut cx = cx(deps, &row)?;
    cx.host_key = Some(fingerprint.to_owned());
    // A host call: no transaction is open while it runs. The server must present the key the
    // person checked.
    let proof = provider.verify_link(account, &cx).await?;
    let Some(key) = proof.host_key else {
        return Err(OneError::invalid(
            "invalid-host-key: this connection's server is not reached over SSH",
        ));
    };
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let pinned = store::pin_host_key(&mut tx, &row.id, &key.key, &key.fingerprint)
        .await?
        .ok_or_else(|| OneError::not_found("connection"))?;
    publish(
        &mut tx,
        actor.workspace,
        "connection.updated",
        connection_event(&pinned),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.accept_host_key",
        &row.id,
        json!({ "from": row.host_key_fingerprint, "to": key.fingerprint }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(pinned)
}

pub(crate) fn connection_event(row: &Connection) -> Value {
    json!({
        "id": row.id,
        "host": row.host,
        "kind": row.kind,
        "status": row.status,
        "at": rfc3339_now(),
    })
}

/// The workspace's connections.
pub(crate) async fn list(deps: &Deps, actor: &Actor) -> Result<Vec<Connection>, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
    store::list_connections(&mut conn, actor.workspace).await
}

/// Unlinks a connection no binding uses.
pub(crate) async fn disconnect(
    deps: &Deps,
    actor: &Actor,
    id: &str,
) -> Result<Connection, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let row = store::connection_by_id(&mut tx, actor.workspace, id, true)
        .await?
        .ok_or_else(|| OneError::not_found("connection"))?;
    let used = store::bindings_of_connection(&mut tx, &row.id).await?;
    if used > 0 {
        return Err(OneError::Conflict(format!(
            "connection-in-use: {used} resource source(s) use this connection; point them elsewhere first"
        )));
    }
    store::delete_connection(&mut tx, &row.id).await?;
    publish(
        &mut tx,
        actor.workspace,
        "connection.deleted",
        connection_event(&row),
    )
    .await?;
    audit(
        &mut tx,
        &actor.principal,
        actor.workspace,
        "sources.disconnect",
        &row.id,
        json!({ "host": row.host, "kind": row.kind, "external_ref": row.external_ref }),
    )
    .await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(row)
}

/// A host's refusal of the stored credential, as the person sees it: reconnect.
pub(crate) fn host_error(e: OneError) -> OneError {
    match e {
        OneError::Forbidden(why) => OneError::Conflict(format!("needs-reconnect: {why}")),
        other => other,
    }
}

/// `owner/name` → a repository address on `host`.
pub(crate) fn repo_ref(host: &str, repo: &str) -> Result<RepoRef, OneError> {
    let repo = repo.trim().trim_end_matches('/');
    let (owner, name) = repo
        .rsplit_once('/')
        .filter(|(o, n)| !o.is_empty() && !n.is_empty())
        .ok_or_else(|| OneError::invalid("`repo` is owner/name"))?;
    if repo
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(OneError::invalid("`repo` is owner/name"));
    }
    Ok(RepoRef {
        host: host.to_owned(),
        owner: owner.to_owned(),
        repo: name.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::{ConnectInput, credential_of, repo_ref};

    fn input(kind: &str) -> ConnectInput {
        ConnectInput {
            request_key: None,
            host: "fake".into(),
            kind: kind.into(),
            label: None,
            installation: None,
            token: None,
            user: None,
            password: None,
            base_url: None,
            internal_url: None,
            host_key: None,
            client_id: None,
            client_secret: None,
            app: None,
        }
    }

    #[test]
    fn each_kind_takes_its_own_fields() {
        let mut i = input("installation");
        assert!(credential_of(&i).is_err(), "no installation id");
        i.installation = Some("42".into());
        assert_eq!(credential_of(&i).unwrap().kind(), "installation");
        i.token = Some("x".into());
        assert!(
            credential_of(&i)
                .unwrap_err()
                .to_string()
                .contains("`token` does not belong")
        );
        let mut t = input("token");
        t.token = Some("  ".into());
        assert!(credential_of(&t).is_err(), "a blank token");
        t.token = Some("glpat".into());
        assert_eq!(credential_of(&t).unwrap().kind(), "token");
        assert_eq!(credential_of(&input("none")).unwrap().kind(), "none");
        // An SSH key is made by the host's provider, never given.
        assert!(credential_of(&input("ssh_key")).is_err());
        // An OAuth application is its id and secret, and nothing else; no other kind takes them.
        let mut o = input("oauth_app");
        assert!(credential_of(&o).is_err(), "no client id");
        o.client_id = Some("cid".into());
        o.client_secret = Some("cs".into());
        assert_eq!(credential_of(&o).unwrap().kind(), "oauth_app");
        o.token = Some("x".into());
        assert!(credential_of(&o).is_err(), "a token beside an application");
        t.client_secret = Some("cs".into());
        assert!(
            credential_of(&t)
                .unwrap_err()
                .to_string()
                .contains("`client_secret` does not belong")
        );
        assert!(
            credential_of(&input("magic"))
                .unwrap_err()
                .to_string()
                .contains("unknown-kind")
        );
    }

    #[test]
    fn repositories_are_owner_slash_name() {
        let r = repo_ref("gitlab", "group/sub/app").unwrap();
        assert_eq!((r.owner.as_str(), r.repo.as_str()), ("group/sub", "app"));
        for bad in ["app", "/app", "a//b", "a/../b", "a/"] {
            assert!(repo_ref("github", bad).is_err(), "{bad}");
        }
    }
}
