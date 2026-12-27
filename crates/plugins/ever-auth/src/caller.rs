//! Which credential a request carries, resolved the same way for both endpoints (spec 009
//! decision 3): a job identity token first, else the principal the platform's resolver found.
//!
//! The platform's resolver turns `Bearer onej_…` into `Anonymous` without a database hit (it is not
//! an API key) and never falls back to the cookie, so the plugin reads that header itself. The
//! person's membership is re-checked on every call: a removed person, or a key for another team,
//! has no identity here.

use std::collections::BTreeSet;

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use ever_one_core::{AccountId, OneError, Principal, SessionId, WorkspaceId};
use ever_one_runner_api::{JobIdentities, JobIdentity};

use crate::{Deps, Refusal, forbidden, unauthenticated};

/// The credential behind a request.
pub(crate) enum Caller {
    /// An API key: `0 login`'s device-grant key or a personal key.
    Key {
        /// The key's principal (the audit actor).
        principal: Principal,
        /// The key's id.
        key: String,
    },
    /// A browser session.
    Session {
        /// The session's id.
        session: SessionId,
    },
    /// A runner job's identity token.
    Job(JobIdentity),
}

/// A resolved caller: who, where, and what they may do there now.
pub(crate) struct Resolved {
    pub(crate) caller: Caller,
    pub(crate) account: AccountId,
    pub(crate) workspace: WorkspaceId,
    /// Effective permission tokens: the role's grants, narrowed by an API key's scopes.
    pub(crate) permissions: BTreeSet<String>,
}

impl Resolved {
    /// `api_key`, `job` or `session`.
    pub(crate) const fn kind(&self) -> &'static str {
        match self.caller {
            Caller::Key { .. } => "api_key",
            Caller::Session { .. } => "session",
            Caller::Job(_) => "job",
        }
    }

    /// The key id, job id or session id. Never a secret.
    pub(crate) fn id(&self) -> String {
        match &self.caller {
            Caller::Key { key, .. } => key.clone(),
            Caller::Session { session } => session.to_string(),
            Caller::Job(job) => job.job_ref.clone(),
        }
    }

    /// What the rate limits count against (`key:<id>`, `job:<kind>:<ref>`, `session:<id>`).
    pub(crate) fn bucket(&self) -> String {
        match &self.caller {
            Caller::Key { key, .. } => format!("key:{key}"),
            Caller::Session { session } => format!("session:{session}"),
            Caller::Job(job) => format!("job:{}:{}", job.kind, job.job_ref),
        }
    }

    /// How the token was asked for, for the audit trail: `api_key`, or the job's kind.
    pub(crate) const fn via(&self) -> &'static str {
        match &self.caller {
            Caller::Key { .. } => "api_key",
            Caller::Session { .. } => "session",
            Caller::Job(job) => job.kind,
        }
    }

    /// Who the audit log names: the key itself, or the person a job runs as (the device-login
    /// audit's precedent; a `Principal::Job` in core is a separate change).
    pub(crate) fn actor(&self) -> Principal {
        match &self.caller {
            Caller::Key { principal, .. } => principal.clone(),
            Caller::Session { session } => Principal::Account {
                account: self.account,
                session: *session,
            },
            Caller::Job(_) => Principal::Account {
                account: self.account,
                session: SessionId::new(),
            },
        }
    }
}

/// The bearer value, when the request carries one.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
}

/// Resolves the caller, or refuses with `unauthenticated` (no identity) or `forbidden` (a team
/// that requires an SSO sign-in this session did not use).
pub(crate) async fn resolve(
    deps: &Deps,
    headers: &HeaderMap,
    principal: Principal,
) -> Result<Resolved, Refusal> {
    if let Some(raw) = bearer(headers)
        && raw.starts_with(JobIdentities::TOKEN_PREFIX)
    {
        let job = deps
            .identities
            .resolve(raw, ever_one_auth::tokens::hash)
            .await?
            .ok_or_else(unauthenticated)?;
        // Under the role the person holds now: a demotion or a removal takes effect at once.
        let permissions = deps
            .tenancy
            .permissions_of(job.workspace, job.account)
            .await?
            .ok_or_else(unauthenticated)?;
        return Ok(Resolved {
            account: job.account,
            workspace: job.workspace,
            permissions,
            caller: Caller::Job(job),
        });
    }
    let account = principal.account().ok_or_else(unauthenticated)?;
    let (workspace, caller) = match &principal {
        Principal::ApiKey { workspace, key, .. } => (
            *workspace,
            Caller::Key {
                principal: principal.clone(),
                key: key.clone(),
            },
        ),
        Principal::Account { session, .. } | Principal::WorkspaceSession { session, .. } => (
            ever_one_tenancy::active_workspace(&deps.pool, &principal)
                .await
                .map_err(|e| match e {
                    OneError::NotFound(_) | OneError::Forbidden(_) => unauthenticated(),
                    other => other.into(),
                })?,
            Caller::Session { session: *session },
        ),
        // The assistant and the platform itself are not a `0`.
        _ => return Err(unauthenticated()),
    };
    let permissions = match deps
        .tenancy
        .effective_permissions(&principal, workspace)
        .await
    {
        Ok(Some(granted)) => granted,
        Ok(None) => return Err(unauthenticated()),
        Err(OneError::Forbidden(why)) => return Err(forbidden(why)),
        Err(other) => return Err(other.into()),
    };
    Ok(Resolved {
        caller,
        account,
        workspace,
        permissions,
    })
}
