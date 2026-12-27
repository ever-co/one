//! The `platform` gate, One's side (spec 027 / H06 decision 4a).
//!
//! A gated route's node asks whether a request passes ([`verdict`]). The request's host token
//! (its cookie) is sealed by the installation's key ring for that host, and names the session,
//! account and workspace it was minted for. It passes while the session is live and the account
//! a member with one of the gate's roles: every ask checks, so a revoked session or a removed
//! member is out within the node's cache. Without a token, or with a stale one, the browser goes
//! to the console's `/gate` page. That page signs the person in (the console's own sign-in) and
//! asks [`start`] for a one-time code, which the browser takes back to the host. The node trades
//! it for the token ([`session`]).

use std::fmt::Write as _;

use ever_one_core::{AccountId, OneError, Principal, WorkspaceId};
use ever_one_crypto::Sealer;
use ever_one_edge_api::{GateCheck, GateGrant, GateOidc, GateSession, GateVerdict};
// One reading of a return path and of an address list for the gate's every side.
pub(crate) use ever_one_edge_api::{gate_lets_in as email_allowed, gate_return as safe_return};
use sha2::{Digest as _, Sha256};
use sqlx::PgPool;

use crate::ops::pg;

/// A host token's longest life, in seconds (never past its session's).
pub(crate) const TOKEN_SECONDS: i64 = 12 * 3600;

/// A one-time code's life, in seconds.
pub(crate) const CODE_SECONDS: i64 = 60;

/// The associated data a host token is sealed under: a token for one host opens for no other.
fn aad(host: &str) -> String {
    format!("domains:gate:{host}")
}

/// The session an `oidc` gate's codes and tokens name: a person signed in at the team's
/// issuer, not in One.
const OIDC: &str = "oidc";

/// What a host token says.
#[derive(serde::Serialize, serde::Deserialize)]
struct Token {
    /// The session ([`OIDC`] for an `oidc` gate's).
    s: String,
    /// The account (the verified address, for an `oidc` gate's).
    a: String,
    /// The workspace.
    w: String,
    /// When it ends (Unix seconds).
    e: i64,
    /// The group that let an `oidc` gate's person in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    g: Option<String>,
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// `text` for a URL's query: unreserved characters as they are, the rest `%XX`.
fn enc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Where a person signs in for `host`, coming back to `uri` there: the console's `/gate` page.
pub(crate) fn sign_in_at(public: &str, host: &str, uri: &str) -> String {
    format!(
        "{}/gate?host={}&return={}",
        public.trim_end_matches('/'),
        enc(host),
        enc(safe_return(uri).unwrap_or("/"))
    )
}

/// Where a person signs in for an `oidc` gate's `host`, coming back to `uri` there: the
/// `sso-oidc` plugin's round trip to the team's issuer.
pub(crate) fn oidc_sign_in_at(public: &str, host: &str, uri: &str) -> String {
    format!(
        "{}/v1/sso-oidc/gate/start?host={}&return={}",
        public.trim_end_matches('/'),
        enc(host),
        enc(safe_return(uri).unwrap_or("/"))
    )
}

/// Whether an `oidc` gate's token `t` passes `rule` as it is now.
fn oidc_verdict(rule: &GateOidc, t: &Token) -> GateVerdict {
    let by_group =
        t.g.as_ref()
            .is_some_and(|g| rule.allowed_groups.contains(g));
    if by_group || email_allowed(&rule.allowed_emails, &t.a) {
        GateVerdict::Allow {
            account: format!("oidc:{}", t.a),
        }
    } else {
        GateVerdict::Deny {
            reason: format!("this app no longer lets in {}", t.a),
        }
    }
}

/// Whether the request `check` describes passes its gate.
///
/// # Errors
/// The store's.
pub(crate) async fn verdict(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    public: &str,
    check: &GateCheck,
) -> Result<GateVerdict, OneError> {
    let sign_in = || GateVerdict::SignIn {
        location: if check.oidc.is_some() {
            oidc_sign_in_at(public, &check.host, &check.uri)
        } else {
            sign_in_at(public, &check.host, &check.uri)
        },
    };
    let (Some(sealer), Some(token)) = (sealer, check.token.as_deref()) else {
        return Ok(sign_in());
    };
    let Some(t) = sealer
        .open_str(token, &aad(&check.host))
        .ok()
        .and_then(|text| serde_json::from_str::<Token>(&text).ok())
    else {
        return Ok(sign_in());
    };
    if t.w != check.workspace.to_string() || t.e <= now() {
        return Ok(sign_in());
    }
    // A token of one kind of gate never passes the other kind.
    match (&check.oidc, t.s == OIDC) {
        (Some(rule), true) => return Ok(oidc_verdict(rule, &t)),
        (Some(_), false) | (None, true) => return Ok(sign_in()),
        (None, false) => {}
    }
    let Ok(account) = t.a.parse::<AccountId>() else {
        return Ok(sign_in());
    };
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM one_sessions
                         WHERE id = $1 AND account_id = $2 AND revoked_at IS NULL
                           AND expires_at > now())",
    )
    .bind(&t.s)
    .bind(&t.a)
    .fetch_one(pool)
    .await
    .map_err(pg)?;
    if !live {
        return Ok(sign_in());
    }
    let mut conn = pool.acquire().await.map_err(pg)?;
    let role = ever_one_tenancy::workspaces::acting_role_of(&mut conn, check.workspace, account)
        .await
        .map_err(OneError::from)?;
    Ok(match role {
        None => GateVerdict::Deny {
            reason: "you are not a member of the team this app belongs to".into(),
        },
        Some(role) if !check.roles.is_empty() && !check.roles.contains(&role) => {
            GateVerdict::Deny {
                reason: format!(
                    "this app lets in the roles {}; yours is {role}",
                    check.roles.join(", ")
                ),
            }
        }
        Some(_) => GateVerdict::Allow { account: t.a },
    })
}

/// The browser's way back to `host` after signing in: a one-time code for it, at
/// `https://<host>/.ever/auth/callback`, returning to `back` there. Only for a host One serves
/// a route of (so the code goes nowhere else), to a person signed in with a browser session who
/// is a member of the team the host's app belongs to; whether their role lets them through is
/// the gate's to say, so a member without it sees why rather than signing in again.
///
/// # Errors
/// `Forbidden` without a browser session, in another team's session, or for someone who is not
/// a member; `NotFound` for a host One serves no app at; `Invalid` for a `back` that is not a
/// path on the host; the store's.
pub(crate) async fn start(
    pool: &PgPool,
    principal: &Principal,
    host: &str,
    back: &str,
) -> Result<String, OneError> {
    let (account, session, only) = match principal {
        Principal::Account { account, session } => (*account, *session, None),
        Principal::WorkspaceSession {
            account,
            session,
            workspace,
        } => (*account, *session, Some(*workspace)),
        _ => {
            return Err(OneError::forbidden(
                "signing in to an app is for a person in a browser session",
            ));
        }
    };
    let host = host.trim().to_ascii_lowercase();
    let back = safe_return(back)
        .ok_or_else(|| OneError::invalid("`return` is a path on the app's host"))?;
    let workspaces: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT workspace_id FROM p_domains.served_hosts WHERE host = $1",
    )
    .bind(&host)
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let [workspace] = workspaces.as_slice() else {
        return Err(OneError::not_found(format!("an app served at {host}")));
    };
    let workspace: WorkspaceId = workspace.parse().map_err(OneError::internal)?;
    if only.is_some_and(|w| w != workspace) {
        return Err(OneError::forbidden(
            "this session is signed in to another team: sign in to the app's team",
        ));
    }
    let mut conn = pool.acquire().await.map_err(pg)?;
    if ever_one_tenancy::workspaces::acting_role_of(&mut conn, workspace, account)
        .await
        .map_err(OneError::from)?
        .is_none()
    {
        return Err(OneError::forbidden(
            "you are not a member of the team this app belongs to",
        ));
    }
    drop(conn);
    let code = hex::encode(rand::random::<[u8; 32]>());
    sqlx::query("DELETE FROM p_domains.gate_codes WHERE expires_at < now()")
        .execute(pool)
        .await
        .map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_domains.gate_codes
             (code_hash, session_id, account_id, workspace_id, host, expires_at)
         VALUES ($1, $2, $3, $4, $5, now() + $6::bigint * interval '1 second')",
    )
    .bind(hash(&code))
    .bind(session.to_string())
    .bind(account.to_string())
    .bind(workspace.to_string())
    .bind(&host)
    .bind(CODE_SECONDS)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(format!(
        "https://{host}/.ever/auth/callback?code={code}&return={}",
        enc(back)
    ))
}

fn hash(code: &str) -> String {
    hex::encode(Sha256::digest(code.as_bytes()))
}

/// The browser's way back to the host after an `oidc` gate's sign-in: a one-time code for
/// `grant`, at `https://<host>/.ever/auth/callback`, only for a host the workspace serves an app
/// at and a path on it.
///
/// # Errors
/// `NotFound` for a host the workspace serves no app at; `Invalid` for a path that leaves the
/// host or an address that is not one; the store's.
pub(crate) async fn grant(pool: &PgPool, grant: &GateGrant) -> Result<String, OneError> {
    let host = grant.host.trim().to_ascii_lowercase();
    let back = safe_return(&grant.back)
        .ok_or_else(|| OneError::invalid("`return` is a path on the app's host"))?;
    if !grant.email.contains('@') {
        return Err(OneError::invalid("the issuer named no address"));
    }
    let served: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_domains.served_hosts WHERE host = $1 AND workspace_id = $2)",
    )
    .bind(&host)
    .bind(grant.workspace.to_string())
    .fetch_one(pool)
    .await
    .map_err(pg)?;
    if !served {
        return Err(OneError::not_found(format!("an app served at {host}")));
    }
    let code = hex::encode(rand::random::<[u8; 32]>());
    sqlx::query("DELETE FROM p_domains.gate_codes WHERE expires_at < now()")
        .execute(pool)
        .await
        .map_err(pg)?;
    sqlx::query(
        "INSERT INTO p_domains.gate_codes
             (code_hash, session_id, account_id, workspace_id, host, oidc_group, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, now() + $7::bigint * interval '1 second')",
    )
    .bind(hash(&code))
    .bind(OIDC)
    .bind(grant.email.to_ascii_lowercase())
    .bind(grant.workspace.to_string())
    .bind(&host)
    .bind(&grant.group)
    .bind(CODE_SECONDS)
    .execute(pool)
    .await
    .map_err(pg)?;
    Ok(format!(
        "https://{host}/.ever/auth/callback?code={code}&return={}",
        enc(back)
    ))
}

/// The token for `host` that the one-time `code` stands for, once: none for a code that is
/// unknown, used, past its minute or for another host, or whose session ended meanwhile.
///
/// # Errors
/// `NotConfigured` without the key ring; the store's.
pub(crate) async fn session(
    pool: &PgPool,
    sealer: Option<&Sealer>,
    host: &str,
    code: &str,
) -> Result<Option<GateSession>, OneError> {
    let sealer = sealer.ok_or_else(|| {
        OneError::NotConfigured("the sign-in gate needs the installation's key ring".into())
    })?;
    let host = host.trim().to_ascii_lowercase();
    let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "DELETE FROM p_domains.gate_codes
          WHERE code_hash = $1 AND host = $2 AND expires_at > now()
         RETURNING session_id, account_id, workspace_id, oidc_group",
    )
    .bind(hash(code))
    .bind(&host)
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    let Some((session, account, workspace, group)) = row else {
        return Ok(None);
    };
    let now = now();
    // An `oidc` gate's person has no session in One: the token's own life bounds it.
    let ends = if session == OIDC {
        Some(now + TOKEN_SECONDS)
    } else {
        sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM expires_at)::BIGINT FROM one_sessions
          WHERE id = $1 AND account_id = $2 AND revoked_at IS NULL AND expires_at > now()",
        )
        .bind(&session)
        .bind(&account)
        .fetch_optional(pool)
        .await
        .map_err(pg)?
    };
    let Some(ends) = ends else {
        return Ok(None);
    };
    let e = ends.min(now + TOKEN_SECONDS);
    let claims = Token {
        s: session,
        a: account,
        w: workspace,
        e,
        g: group,
    };
    let text = serde_json::to_string(&claims).map_err(OneError::internal)?;
    let cookie = sealer
        .seal_str(&text, &aad(&host))
        .map_err(OneError::internal)?;
    Ok(Some(GateSession {
        token: cookie,
        max_age_s: u32::try_from((e - now).max(0)).unwrap_or(u32::MAX),
    }))
}

#[cfg(test)]
mod tests {
    use super::{email_allowed, enc, oidc_sign_in_at, safe_return, sign_in_at};

    /// An `oidc` gate lets in an address exactly, or a whole domain by `@domain`, whatever
    /// the case; a domain entry never lets in a look-alike domain; the sign-in starts at the
    /// `sso-oidc` round trip.
    #[test]
    fn an_oidc_gate_lets_in_addresses_and_domains() {
        let allowed = vec!["ada@example.com".to_owned(), "@corp.example".to_owned()];
        for yes in ["ada@example.com", "ADA@Example.com", "bob@corp.example"] {
            assert!(email_allowed(&allowed, yes), "{yes}");
        }
        for no in [
            "eve@example.com",
            "bob@evilcorp.example",
            "@corp.example",
            "bob@corp.example.evil",
        ] {
            assert!(!email_allowed(&allowed, no), "{no}");
        }
        assert_eq!(
            oidc_sign_in_at("https://one.example", "app.example.com", "/x?y=1"),
            "https://one.example/v1/sso-oidc/gate/start?host=app.example.com&return=/x%3Fy%3D1"
        );
    }

    /// The gate returns only to a path on the host, never to another origin, however the
    /// browser would read it.
    #[test]
    fn the_gate_returns_only_to_a_path_on_the_host() {
        for ok in ["/", "/admin?tab=1", "/a/b#c"] {
            assert_eq!(safe_return(ok), Some(ok));
        }
        for bad in [
            "",
            "https://evil.example",
            "//evil.example",
            "/\\evil.example",
            "/\t/evil.example",
            "evil",
        ] {
            assert_eq!(safe_return(bad), None, "{bad:?}");
        }
        assert_eq!(
            sign_in_at("https://one.example/", "app.example.com", "/admin?x=1&y=2"),
            "https://one.example/gate?host=app.example.com&return=/admin%3Fx%3D1%26y%3D2"
        );
        assert_eq!(
            sign_in_at("https://one.example", "app.example.com", "//evil"),
            "https://one.example/gate?host=app.example.com&return=/"
        );
        assert_eq!(enc("a b&c"), "a%20b%26c");
    }
}
