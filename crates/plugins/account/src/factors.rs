//! Second factors (spec 044 decision 26a, A-H23-16): passkeys (`WebAuthn`), TOTP authenticators,
//! ten single-use recovery codes, and a step-up that counts as a recent sign-in.
//!
//! - Adding or removing a factor, and new recovery codes, need a sign-in or a step-up from the
//!   last ten minutes ([`FRESH_MINUTES`]): a stolen older session cannot plant its own
//!   authenticator or take the account's away.
//! - A step-up records a proof on the browser session (`one_session_proofs`), which is what
//!   `recent_auth_minutes` (decision 18) reads.
//! - Every attempt is counted before its code is checked; the sixth wrong one in a row locks
//!   checking for fifteen minutes. A request with nothing to check (no authenticator, no codes
//!   left, no passkey challenge) is not counted.
//! - A passkey registers and steps up through the browser's `WebAuthn` ceremonies: the server
//!   issues each challenge, used once, and checks the answer against the installation's own
//!   origin ([`ever_one_crypto::webauthn`]).
//! - Enrolment, use and removal are audited (`account.factor_added|used|removed`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use ever_one_auth::{accounts, sessions};
use ever_one_core::{AccountId, OneError, SessionId};
use ever_one_crypto::totp;
use ever_one_crypto::webauthn::{self, RelyingParty};
use ever_one_http_api::{ApiError, ApiResult, SignedIn};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row as _};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::{Deps, browser_only, db, pg};

/// How recent a sign-in or step-up must be to change factors.
pub(crate) const FRESH_MINUTES: i32 = 10;
/// Recovery codes issued at a time.
pub(crate) const RECOVERY_CODES: usize = 10;
/// The most factors one account holds (confirmed or not).
const MAX_FACTORS: i64 = 10;
/// Wrong codes in a row before checking locks.
const MAX_FAILURES: i32 = 5;

/// The proof method a TOTP step-up records on the session.
pub(crate) const PROOF_TOTP: &str = "totp";
/// The proof method a recovery-code step-up records on the session.
pub(crate) const PROOF_RECOVERY: &str = "recovery_code";
/// The proof method a passkey step-up records on the session.
pub(crate) const PROOF_PASSKEY: &str = "passkey";
/// How long a passkey ceremony (registration or step-up) may take.
const CEREMONY_MINUTES: i32 = 5;

/// The sealed TOTP secrets, so `ever-one reseal` moves them to the current key.
pub(crate) const SECRET_COLUMN: ever_one_plugin_api::SealedColumn =
    ever_one_plugin_api::SealedColumn {
        table: "p_account.factors",
        column: "secret_sealed",
        key: &["id"],
        aad: "account:totp:{account_id}:{id}",
        seals_plain: false,
    };

/// The AAD a factor's secret is sealed under; [`SECRET_COLUMN`]'s template names the same.
fn secret_aad(account: &str, id: &str) -> String {
    format!("account:totp:{account}:{id}")
}

/// A time as RFC 3339, or `null`.
fn ts(t: Option<OffsetDateTime>) -> Value {
    t.and_then(|t| t.format(&Rfc3339).ok())
        .map_or(Value::Null, Value::String)
}

fn sealing(e: impl std::fmt::Display) -> ApiError {
    ApiError::from(OneError::internal(e.to_string()))
}

/// A recovery code as shown once: 16 base32 characters (80 bits) in groups of four.
fn new_recovery_code() -> String {
    let bytes: [u8; 10] = rand::random();
    let raw = totp::base32(&bytes).to_lowercase();
    raw.as_bytes()
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

/// What is kept of a recovery code: SHA-256 of the account and the code without dashes or case,
/// so a code typed as `ABCD EFGH …` still matches and a hash copied to another account does not.
fn recovery_hash(account: &str, code: &str) -> String {
    let normal: String = code
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        format!("{account}:{normal}").as_bytes(),
    );
    hex::encode(digest.as_ref())
}

/// Whether the session signed in or stepped up within [`FRESH_MINUTES`].
async fn fresh(conn: &mut PgConnection, session: SessionId, account: AccountId) -> ApiResult<bool> {
    let fresh: Option<bool> = sqlx::query_scalar(
        "SELECT greatest(s.created_at, (SELECT max(p.proven_at) FROM one_session_proofs p
                                         WHERE p.session_id = s.id))
                > now() - make_interval(mins => $3)
           FROM one_sessions s WHERE s.id = $1 AND s.account_id = $2",
    )
    .bind(session.to_string())
    .bind(account.to_string())
    .bind(FRESH_MINUTES)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(fresh.unwrap_or(false))
}

async fn require_fresh(
    conn: &mut PgConnection,
    session: SessionId,
    account: AccountId,
) -> ApiResult<()> {
    if fresh(conn, session, account).await? {
        Ok(())
    } else {
        Err(ApiError::forbidden(format!(
            "sign in again or step up (within the last {FRESH_MINUTES} minutes) to change your \
             second factors"
        )))
    }
}

async fn audit(
    conn: &mut PgConnection,
    signed_in: &SignedIn,
    action: &str,
    target: String,
    data: Value,
) -> ApiResult<()> {
    ever_one_audit::record(
        conn,
        &ever_one_audit::Entry::new(&signed_in.principal, action)
            .target(target)
            .data(data),
    )
    .await
    .map_err(db)?;
    Ok(())
}

async fn recovery_left(conn: &mut PgConnection, account: &str) -> ApiResult<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_account.recovery_codes WHERE account_id = $1 AND used_at IS NULL",
    )
    .bind(account)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Replaces the account's recovery codes with [`RECOVERY_CODES`] new ones and returns them.
async fn renew_codes(conn: &mut PgConnection, account: &str) -> ApiResult<Vec<String>> {
    sqlx::query("DELETE FROM p_account.recovery_codes WHERE account_id = $1")
        .bind(account)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    let codes: Vec<String> = (0..RECOVERY_CODES).map(|_| new_recovery_code()).collect();
    let hashes: Vec<String> = codes.iter().map(|c| recovery_hash(account, c)).collect();
    sqlx::query(
        "INSERT INTO p_account.recovery_codes (account_id, code_hash)
         SELECT $1, h FROM unnest($2::text[]) AS h",
    )
    .bind(account)
    .bind(&hashes)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(codes)
}

// ── listing ─────────────────────────────────────────────────────────────────

/// `GET /v1/account/factors`: the account's factors (never a secret) and its unused codes.
pub(crate) async fn list(State(deps): State<Deps>, signed_in: SignedIn) -> ApiResult<Json<Value>> {
    browser_only(&signed_in)?;
    let account = signed_in.account.to_string();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let rows = sqlx::query(
        "SELECT id, kind, name, confirmed_at, created_at, last_used_at
           FROM p_account.factors WHERE account_id = $1 ORDER BY created_at, id",
    )
    .bind(&account)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let factors = rows
        .iter()
        .map(|r| {
            let confirmed: Option<OffsetDateTime> = r.try_get("confirmed_at")?;
            Ok(json!({
                "id": r.try_get::<String, _>("id")?,
                "kind": r.try_get::<String, _>("kind")?,
                "name": r.try_get::<String, _>("name")?,
                "confirmed": confirmed.is_some(),
                "confirmed_at": ts(confirmed),
                "created_at": ts(Some(r.try_get("created_at")?)),
                "last_used_at": ts(r.try_get("last_used_at")?),
            }))
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(pg)?;
    let left = recovery_left(&mut conn, &account).await?;
    Ok(Json(
        json!({ "factors": factors, "recovery_codes_left": left }),
    ))
}

// ── TOTP enrolment ──────────────────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewFactor {
    #[serde(default)]
    name: Option<String>,
}

/// The factor's name as given (trimmed), or `default`; at most 64 characters.
fn factor_name(body: Option<Json<NewFactor>>, default: &str) -> ApiResult<String> {
    let name = body
        .and_then(|Json(b)| b.name)
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| default.to_owned());
    if name.chars().count() > 64 {
        return Err(ApiError::invalid(
            "a factor's name is at most 64 characters",
        ));
    }
    Ok(name)
}

/// Clears the account's pending factors of `kind` and refuses a new one past [`MAX_FACTORS`].
async fn make_room(conn: &mut PgConnection, account: &str, kind: &str) -> ApiResult<()> {
    sqlx::query(
        "DELETE FROM p_account.factors
          WHERE account_id = $1 AND kind = $2 AND confirmed_at IS NULL",
    )
    .bind(account)
    .bind(kind)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    let held: i64 =
        sqlx::query_scalar("SELECT count(*) FROM p_account.factors WHERE account_id = $1")
            .bind(account)
            .fetch_one(&mut *conn)
            .await
            .map_err(pg)?;
    if held >= MAX_FACTORS {
        return Err(ApiError::conflict(format!(
            "an account holds at most {MAX_FACTORS} second factors: remove one first"
        )));
    }
    Ok(())
}

/// The account's primary email, which authenticators show for the account.
async fn email(conn: &mut PgConnection, account: AccountId) -> ApiResult<String> {
    accounts::get(conn, account)
        .await
        .map_err(db)?
        .map(|a| a.email)
        .ok_or_else(|| ApiError::not_found("account"))
}

/// `POST /v1/account/factors/totp`: a new authenticator, pending until a first code confirms it.
/// An earlier pending one is replaced.
pub(crate) async fn enrol_totp(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    body: Option<Json<NewFactor>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let session = browser_only(&signed_in)?;
    let name = factor_name(body, "Authenticator app")?;
    let account = signed_in.account.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    require_fresh(&mut tx, session, signed_in.account).await?;
    make_room(&mut tx, &account, "totp").await?;
    let shown_as = email(&mut tx, signed_in.account).await?;
    let id = ulid::Ulid::new().to_string().to_lowercase();
    let secret: [u8; 20] = rand::random();
    let sealed = deps
        .sealer
        .seal(&secret, &secret_aad(&account, &id))
        .map_err(sealing)?;
    sqlx::query(
        "INSERT INTO p_account.factors (id, account_id, kind, name, secret_sealed)
         VALUES ($1, $2, 'totp', $3, $4)",
    )
    .bind(&id)
    .bind(&account)
    .bind(&name)
    .bind(&sealed)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    let encoded = totp::base32(&secret);
    // Authenticator apps show the label as the account's line, so it names the account.
    let label = format!("{}:{shown_as}", deps.issuer);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "secret": encoded,
            "otpauth_url": format!(
                "otpauth://totp/{}?secret={encoded}&issuer={}&algorithm=SHA1&digits=6&period=30",
                urlencode(&label),
                urlencode(&deps.issuer)
            ),
        })),
    ))
}

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Confirm {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    passkey: Option<PasskeyAnswer>,
}

/// What a browser sends back from a `WebAuthn` ceremony (`PublicKeyCredential.toJSON()`); fields
/// this server does not read are ignored.
#[derive(Debug, Deserialize)]
pub(crate) struct PasskeyAnswer {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    response: PasskeyResponse,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PasskeyResponse {
    #[serde(rename = "clientDataJSON")]
    client_data_json: String,
    #[serde(default)]
    attestation_object: Option<String>,
    #[serde(default)]
    authenticator_data: Option<String>,
    #[serde(default)]
    signature: Option<String>,
}

/// `POST /v1/account/factors/{id}/confirm`: a first code (`code`) proves an authenticator, the
/// browser's answer to the registration options (`passkey`) a passkey. The account's first factor
/// also brings its recovery codes, shown this once.
pub(crate) async fn confirm(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
    Json(body): Json<Confirm>,
) -> ApiResult<Json<Value>> {
    let session = browser_only(&signed_in)?;
    let account = signed_in.account.to_string();
    {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        require_fresh(&mut conn, session, signed_in.account).await?;
    }
    let (kind, factor, registered) = match (body.code, body.passkey) {
        (Some(code), None) => {
            let checked = check_code(&deps, &signed_in, &code, Some(&id)).await?;
            (PROOF_TOTP, checked.factor, None)
        }
        (None, Some(answer)) => {
            let registered = register_passkey(&deps, &account, &id, &answer).await?;
            (PROOF_PASSKEY, id, Some(registered))
        }
        _ => {
            return Err(ApiError::invalid(
                "give either `code` (from your authenticator) or `passkey` (the browser's answer)",
            ));
        }
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    lock_account(&mut tx, &account).await?;
    let first: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM p_account.factors
                             WHERE account_id = $1 AND confirmed_at IS NOT NULL)",
    )
    .bind(&account)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let confirmed = sqlx::query(
        "UPDATE p_account.factors
            SET confirmed_at = now(), last_used_at = now(), challenge = NULL,
                credential_id = coalesce($3, credential_id),
                public_key = coalesce($4, public_key),
                sign_count = coalesce($5, sign_count)
          WHERE id = $1 AND account_id = $2 AND confirmed_at IS NULL",
    )
    .bind(&factor)
    .bind(&account)
    .bind(
        registered
            .as_ref()
            .map(|r| webauthn::b64url(&r.credential_id)),
    )
    .bind(registered.as_ref().map(|r| webauthn::b64url(&r.public_key)))
    .bind(registered.as_ref().map(|r| i64::from(r.sign_count)))
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        if e.as_database_error()
            .is_some_and(|d| d.code().as_deref() == Some("23505"))
        {
            ApiError::conflict("this passkey is already one of your factors")
        } else {
            pg(e)
        }
    })?
    .rows_affected();
    if confirmed != 1 {
        return Err(ApiError::conflict(
            "this authenticator is already confirmed",
        ));
    }
    let codes = if first {
        Some(renew_codes(&mut tx, &account).await?)
    } else {
        None
    };
    set_flag(&mut tx, &account, true).await?;
    prove(&mut tx, session, kind).await?;
    audit(
        &mut tx,
        &signed_in,
        "account.factor_added",
        format!("factor:{factor}"),
        json!({ "kind": kind, "recovery_codes": codes.is_some() }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(json!({ "id": factor, "recovery_codes": codes })))
}

/// `DELETE /v1/account/factors/{id}`. Removing the last factor also drops the recovery codes.
pub(crate) async fn remove(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let session = browser_only(&signed_in)?;
    let account = signed_in.account.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    require_fresh(&mut tx, session, signed_in.account).await?;
    lock_account(&mut tx, &account).await?;
    let removed: Option<(String, bool)> = sqlx::query_as(
        "DELETE FROM p_account.factors WHERE id = $1 AND account_id = $2
         RETURNING kind, confirmed_at IS NOT NULL",
    )
    .bind(&id)
    .bind(&account)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let Some((kind, was_confirmed)) = removed else {
        return Err(ApiError::not_found("factor"));
    };
    let none_left: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM p_account.factors
                             WHERE account_id = $1 AND confirmed_at IS NOT NULL)",
    )
    .bind(&account)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if none_left && was_confirmed {
        // A team that requires a second factor keeps its members holding one: add another first.
        let requiring: Option<String> = sqlx::query_scalar(
            "SELECT w.name FROM one_memberships m JOIN one_workspaces w ON w.id = m.workspace_id
              WHERE m.account_id = $1 AND w.require_second_factor AND w.deleted_at IS NULL
              ORDER BY w.name LIMIT 1",
        )
        .bind(&account)
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?;
        if let Some(team) = requiring {
            return Err(ApiError::conflict(format!(
                "the team {team} requires a second factor: add another before removing your last"
            )));
        }
        set_flag(&mut tx, &account, false).await?;
    }
    if none_left {
        sqlx::query("DELETE FROM p_account.recovery_codes WHERE account_id = $1")
            .bind(&account)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
    }
    audit(
        &mut tx,
        &signed_in,
        "account.factor_removed",
        format!("factor:{id}"),
        json!({ "kind": kind, "last": none_left }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/account/recovery-codes`: ten new codes; the old ones stop working.
pub(crate) async fn renew_recovery_codes(
    State(deps): State<Deps>,
    signed_in: SignedIn,
) -> ApiResult<Json<Value>> {
    let session = browser_only(&signed_in)?;
    let account = signed_in.account.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    require_fresh(&mut tx, session, signed_in.account).await?;
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_account.factors
                         WHERE account_id = $1 AND confirmed_at IS NOT NULL)",
    )
    .bind(&account)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if !any {
        return Err(ApiError::conflict(
            "add an authenticator first: recovery codes back up a second factor",
        ));
    }
    let codes = renew_codes(&mut tx, &account).await?;
    audit(
        &mut tx,
        &signed_in,
        "account.factor_added",
        format!("account:{account}"),
        json!({ "kind": "recovery_codes" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(json!({ "recovery_codes": codes })))
}

// ── step-up ─────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepUp {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    recovery_code: Option<String>,
    #[serde(default)]
    passkey: Option<PasskeyAnswer>,
}

/// `POST /v1/account/step-up`: a TOTP code, a passkey's answer to the challenge from
/// `POST /v1/account/step-up/passkey`, or a recovery code proves the person again, which counts as
/// a recent sign-in for `recent_auth_minutes`.
pub(crate) async fn step_up(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    Json(body): Json<StepUp>,
) -> ApiResult<Json<Value>> {
    let session = browser_only(&signed_in)?;
    let account = signed_in.account.to_string();
    let (method, factor) = match (body.code, body.recovery_code, body.passkey) {
        (Some(code), None, None) => {
            let checked = check_code(&deps, &signed_in, &code, None).await?;
            (PROOF_TOTP, Some(checked.factor))
        }
        (None, Some(code), None) => {
            use_recovery_code(&deps, &signed_in, &code).await?;
            (PROOF_RECOVERY, None)
        }
        (None, None, Some(answer)) => {
            let factor = use_passkey(&deps, &signed_in, session, &answer).await?;
            (PROOF_PASSKEY, Some(factor))
        }
        _ => {
            return Err(ApiError::invalid(
                "give one of `code` (from your authenticator), `passkey` or `recovery_code`",
            ));
        }
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    prove(&mut tx, session, method).await?;
    let left = recovery_left(&mut tx, &account).await?;
    audit(
        &mut tx,
        &signed_in,
        "account.factor_used",
        factor
            .as_ref()
            .map_or_else(|| format!("account:{account}"), |f| format!("factor:{f}")),
        if method == PROOF_RECOVERY {
            json!({ "kind": "recovery_code", "recovery_codes_left": left })
        } else {
            json!({ "kind": method })
        },
    )
    .await?;
    let proven_at: OffsetDateTime = sqlx::query_scalar(
        "SELECT proven_at FROM one_session_proofs WHERE session_id = $1 AND method = $2",
    )
    .bind(session.to_string())
    .bind(method)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    Ok(Json(json!({
        "method": method,
        "proven_at": ts(Some(proven_at)),
        "recovery_codes_left": left,
    })))
}

/// Records the step-up on the session; it lasts as long as a session does.
async fn prove(conn: &mut PgConnection, session: SessionId, method: &str) -> ApiResult<()> {
    sessions::add_proof(
        conn,
        session,
        method,
        OffsetDateTime::now_utc() + sessions::SESSION_TTL,
    )
    .await
    .map_err(db)
}

/// Counts an attempt before anything is checked, in one statement, so parallel guesses cannot all
/// slip past the limit. Errs once the account is locked.
async fn count_attempt(conn: &mut PgConnection, account: &str) -> ApiResult<()> {
    let locked: bool = sqlx::query_scalar(
        "INSERT INTO p_account.attempts AS a (account_id, failures) VALUES ($1, 1)
         ON CONFLICT (account_id) DO UPDATE SET
             failures = CASE
                 WHEN a.locked_until > now() THEN a.failures
                 WHEN a.locked_until IS NOT NULL THEN 1
                 ELSE a.failures + 1 END,
             locked_until = CASE
                 WHEN a.locked_until > now() THEN a.locked_until
                 WHEN a.locked_until IS NULL AND a.failures + 1 > $2
                     THEN now() + interval '15 minutes'
                 ELSE NULL END
         RETURNING locked_until IS NOT NULL AND locked_until > now()",
    )
    .bind(account)
    .bind(MAX_FAILURES)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    if locked {
        Err(ApiError::too_many(
            "too many wrong codes: checking is locked for fifteen minutes",
        ))
    } else {
        Ok(())
    }
}

async fn clear_attempts(conn: &mut PgConnection, account: &str) -> ApiResult<()> {
    sqlx::query("DELETE FROM p_account.attempts WHERE account_id = $1")
        .bind(account)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

struct Checked {
    factor: String,
}

/// Checks a TOTP code against one pending factor (`only`, confirming) or every confirmed one, and
/// uses its time step so the code works once.
async fn check_code(
    deps: &Deps,
    signed_in: &SignedIn,
    code: &str,
    only: Option<&str>,
) -> ApiResult<Checked> {
    let account = signed_in.account.to_string();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let rows = sqlx::query(
        "SELECT id, secret_sealed FROM p_account.factors
          WHERE account_id = $1 AND kind = 'totp' AND secret_sealed IS NOT NULL
            AND CASE WHEN $2::text IS NULL THEN confirmed_at IS NOT NULL
                     ELSE id = $2 AND confirmed_at IS NULL END
          ORDER BY created_at, id",
    )
    .bind(&account)
    .bind(only)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    if rows.is_empty() {
        return Err(match only {
            Some(_) => ApiError::not_found("pending authenticator"),
            None => ApiError::conflict("add an authenticator first"),
        });
    }
    count_attempt(&mut conn, &account).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut matched = None;
    for row in &rows {
        let id: String = row.try_get("id").map_err(pg)?;
        let sealed: String = row.try_get("secret_sealed").map_err(pg)?;
        let secret = deps
            .sealer
            .open(&sealed, &secret_aad(&account, &id))
            .map_err(sealing)?;
        if let Some(step) = totp::verify(&secret, code, now) {
            matched = Some((id, step));
            break;
        }
    }
    let Some((factor, step)) = matched else {
        audit(
            &mut conn,
            signed_in,
            "account.factor_failed",
            format!("account:{account}"),
            json!({ "kind": "totp" }),
        )
        .await?;
        return Err(ApiError::forbidden("that code is not valid"));
    };
    let fresh = sqlx::query(
        "INSERT INTO p_account.used_steps (factor_id, step) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(&factor)
    .bind(step)
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1;
    if !fresh {
        // Not cleared: replaying a code someone saw must not reset the count.
        return Err(ApiError::forbidden("that code was already used"));
    }
    clear_attempts(&mut conn, &account).await?;
    sqlx::query("DELETE FROM p_account.used_steps WHERE factor_id = $1 AND step < $2")
        .bind(&factor)
        .bind(step - 10)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    sqlx::query("UPDATE p_account.factors SET last_used_at = now() WHERE id = $1")
        .bind(&factor)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(Checked { factor })
}

/// Uses one recovery code (each works once).
async fn use_recovery_code(deps: &Deps, signed_in: &SignedIn, code: &str) -> ApiResult<()> {
    let account = signed_in.account.to_string();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    if recovery_left(&mut conn, &account).await? == 0 {
        return Err(ApiError::conflict("no recovery codes left"));
    }
    count_attempt(&mut conn, &account).await?;
    let used = sqlx::query(
        "UPDATE p_account.recovery_codes SET used_at = now()
          WHERE account_id = $1 AND code_hash = $2 AND used_at IS NULL",
    )
    .bind(&account)
    .bind(recovery_hash(&account, code))
    .execute(&mut *conn)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1;
    if !used {
        audit(
            &mut conn,
            signed_in,
            "account.factor_failed",
            format!("account:{account}"),
            json!({ "kind": "recovery_code" }),
        )
        .await?;
        return Err(ApiError::forbidden(
            "that recovery code is not valid or was already used",
        ));
    }
    clear_attempts(&mut conn, &account).await
}

// ── passkeys ────────────────────────────────────────────────────────────────

/// The installation as a `WebAuthn` relying party, or 409 when its public URL has no host name.
fn relying_party(deps: &Deps) -> ApiResult<&RelyingParty> {
    deps.rp.as_ref().ok_or_else(|| {
        ApiError::conflict(
            "passkeys need the installation's public URL to name a host, not an address",
        )
    })
}

fn refused(e: &webauthn::WebauthnError) -> ApiError {
    ApiError::forbidden(format!("the passkey's answer was refused: {e}"))
}

/// A field of the browser's answer, base64url.
fn answer_bytes(value: Option<&String>, what: &'static str) -> ApiResult<Vec<u8>> {
    let text =
        value.ok_or_else(|| ApiError::invalid(format!("the passkey's answer has no {what}")))?;
    webauthn::from_b64url(text, what).map_err(|e| ApiError::invalid(e.to_string()))
}

fn new_challenge() -> String {
    let challenge: [u8; 32] = rand::random();
    webauthn::b64url(&challenge)
}

/// `POST /v1/account/factors/passkey`: a new passkey, pending until the browser's answer to the
/// returned options (`navigator.credentials.create`) confirms it. An earlier pending one is
/// replaced.
pub(crate) async fn enrol_passkey(
    State(deps): State<Deps>,
    signed_in: SignedIn,
    body: Option<Json<NewFactor>>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let session = browser_only(&signed_in)?;
    let rp = relying_party(&deps)?;
    let name = factor_name(body, "Passkey")?;
    let account = signed_in.account.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    require_fresh(&mut tx, session, signed_in.account).await?;
    make_room(&mut tx, &account, "passkey").await?;
    let shown_as = email(&mut tx, signed_in.account).await?;
    let held: Vec<String> = sqlx::query_scalar(
        "SELECT credential_id FROM p_account.factors
          WHERE account_id = $1 AND credential_id IS NOT NULL ORDER BY created_at, id",
    )
    .bind(&account)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let id = ulid::Ulid::new().to_string().to_lowercase();
    let challenge = new_challenge();
    sqlx::query(
        "INSERT INTO p_account.factors (id, account_id, kind, name, challenge)
         VALUES ($1, $2, 'passkey', $3, $4)",
    )
    .bind(&id)
    .bind(&account)
    .bind(&name)
    .bind(&challenge)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    tx.commit().await.map_err(pg)?;
    let algorithms: Vec<Value> = webauthn::ALGORITHMS
        .iter()
        .map(|alg| json!({ "type": "public-key", "alg": alg }))
        .collect();
    let exclude: Vec<Value> = held
        .iter()
        .map(|c| json!({ "type": "public-key", "id": c }))
        .collect();
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "options": { "publicKey": {
                "rp": { "id": rp.id, "name": deps.issuer },
                "user": {
                    "id": webauthn::b64url(account.as_bytes()),
                    "name": shown_as,
                    "displayName": shown_as,
                },
                "challenge": challenge,
                "pubKeyCredParams": algorithms,
                "timeout": CEREMONY_MINUTES * 60_000,
                "attestation": "none",
                "authenticatorSelection": {
                    "residentKey": "preferred",
                    "userVerification": "preferred",
                },
                "excludeCredentials": exclude,
            }},
        })),
    ))
}

/// Checks the browser's answer to a pending passkey's registration options; the challenge must
/// be from the last [`CEREMONY_MINUTES`].
async fn register_passkey(
    deps: &Deps,
    account: &str,
    id: &str,
    answer: &PasskeyAnswer,
) -> ApiResult<webauthn::Registration> {
    let rp = relying_party(deps)?;
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let pending: Option<(Option<String>, bool)> = sqlx::query_as(
        "SELECT challenge, created_at > now() - make_interval(mins => $3)
           FROM p_account.factors
          WHERE id = $1 AND account_id = $2 AND kind = 'passkey' AND confirmed_at IS NULL",
    )
    .bind(id)
    .bind(account)
    .bind(CEREMONY_MINUTES)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    let Some((Some(challenge), live)) = pending else {
        return Err(ApiError::not_found("pending passkey"));
    };
    if !live {
        return Err(ApiError::conflict(
            "this passkey's registration took too long: start again",
        ));
    }
    if answer.kind != "public-key" {
        return Err(ApiError::invalid(
            "the passkey's answer is not a public-key credential",
        ));
    }
    let registered = webauthn::verify_registration(
        rp,
        &webauthn::from_b64url(&challenge, "challenge").map_err(|e| refused(&e))?,
        &answer_bytes(Some(&answer.response.client_data_json), "clientDataJSON")?,
        &answer_bytes(
            answer.response.attestation_object.as_ref(),
            "attestationObject",
        )?,
    )
    .map_err(|e| refused(&e))?;
    if answer_bytes(Some(&answer.id), "id")? != registered.credential_id {
        return Err(ApiError::forbidden(
            "the passkey's answer was refused: its id is not the registered credential's",
        ));
    }
    Ok(registered)
}

/// `POST /v1/account/step-up/passkey`: a challenge for this session's passkey step-up and the
/// account's passkeys, as options for `navigator.credentials.get`. The answer goes to
/// `POST /v1/account/step-up` as `passkey`. A newer challenge replaces the session's last.
pub(crate) async fn passkey_challenge(
    State(deps): State<Deps>,
    signed_in: SignedIn,
) -> ApiResult<Json<Value>> {
    let session = browser_only(&signed_in)?;
    let rp = relying_party(&deps)?;
    let account = signed_in.account.to_string();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let held: Vec<String> = sqlx::query_scalar(
        "SELECT credential_id FROM p_account.factors
          WHERE account_id = $1 AND kind = 'passkey' AND confirmed_at IS NOT NULL
          ORDER BY created_at, id",
    )
    .bind(&account)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    if held.is_empty() {
        return Err(ApiError::conflict("add a passkey first"));
    }
    // Challenges nobody answered in time are of no use to anyone.
    sqlx::query("DELETE FROM p_account.challenges WHERE expires_at < now()")
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    let challenge = new_challenge();
    sqlx::query(
        "INSERT INTO p_account.challenges (session_id, account_id, challenge, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(mins => $4))
         ON CONFLICT (session_id) DO UPDATE
            SET account_id = EXCLUDED.account_id, challenge = EXCLUDED.challenge,
                expires_at = EXCLUDED.expires_at",
    )
    .bind(session.to_string())
    .bind(&account)
    .bind(&challenge)
    .bind(CEREMONY_MINUTES)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    let allow: Vec<Value> = held
        .iter()
        .map(|c| json!({ "type": "public-key", "id": c }))
        .collect();
    Ok(Json(json!({ "publicKey": {
        "challenge": challenge,
        "rpId": rp.id,
        "allowCredentials": allow,
        "userVerification": "preferred",
        "timeout": CEREMONY_MINUTES * 60_000,
    }})))
}

/// Checks a passkey's answer to the session's challenge, which it uses up whatever the outcome.
/// A counter that does not grow (when either side keeps one) means a copied key: refused.
async fn use_passkey(
    deps: &Deps,
    signed_in: &SignedIn,
    session: SessionId,
    answer: &PasskeyAnswer,
) -> ApiResult<String> {
    let rp = relying_party(deps)?;
    let account = signed_in.account.to_string();
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let challenge: Option<Option<String>> = sqlx::query_scalar(
        "DELETE FROM p_account.challenges WHERE session_id = $1 AND account_id = $2
         RETURNING CASE WHEN expires_at > now() THEN challenge END",
    )
    .bind(session.to_string())
    .bind(&account)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    let Some(challenge) = challenge.flatten() else {
        return Err(ApiError::conflict(
            "ask for a passkey challenge first (POST /v1/account/step-up/passkey)",
        ));
    };
    let credential = webauthn::b64url(&answer_bytes(Some(&answer.id), "id")?);
    let row: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT id, public_key, sign_count FROM p_account.factors
          WHERE account_id = $1 AND kind = 'passkey' AND confirmed_at IS NOT NULL
            AND credential_id = $2",
    )
    .bind(&account)
    .bind(&credential)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    count_attempt(&mut conn, &account).await?;
    let Some((factor, public_key, stored)) = row else {
        audit(
            &mut conn,
            signed_in,
            "account.factor_failed",
            format!("account:{account}"),
            json!({ "kind": "passkey" }),
        )
        .await?;
        return Err(ApiError::forbidden("that passkey is not one of yours"));
    };
    let public_key = webauthn::from_b64url(&public_key, "public key")
        .map_err(|e| ApiError::from(OneError::internal(e.to_string())))?;
    let checked = webauthn::verify_assertion(
        rp,
        &webauthn::from_b64url(&challenge, "challenge").map_err(|e| refused(&e))?,
        &public_key,
        &answer_bytes(Some(&answer.response.client_data_json), "clientDataJSON")?,
        &answer_bytes(
            answer.response.authenticator_data.as_ref(),
            "authenticatorData",
        )?,
        &answer_bytes(answer.response.signature.as_ref(), "signature")?,
    );
    let mut reason = match &checked {
        Err(_) => Some("answer"),
        Ok(a) if (a.sign_count != 0 || stored != 0) && i64::from(a.sign_count) <= stored => {
            Some("counter")
        }
        Ok(_) => None,
    };
    if reason.is_none() {
        // The counter moves only forward, checked again as it is written: two answers from a
        // copied key at the same moment cannot both pass.
        let sign_count = checked.as_ref().map_or(0, |a| i64::from(a.sign_count));
        let moved = sqlx::query(
            "UPDATE p_account.factors SET sign_count = $2, last_used_at = now()
              WHERE id = $1 AND ($2 > sign_count OR ($2 = 0 AND sign_count = 0))",
        )
        .bind(&factor)
        .bind(sign_count)
        .execute(&mut *conn)
        .await
        .map_err(pg)?
        .rows_affected();
        if moved != 1 {
            reason = Some("counter");
        }
    }
    if let Some(reason) = reason {
        audit(
            &mut conn,
            signed_in,
            "account.factor_failed",
            format!("factor:{factor}"),
            json!({ "kind": "passkey", "reason": reason }),
        )
        .await?;
        return Err(match checked {
            Err(e) => refused(&e),
            Ok(_) => {
                ApiError::forbidden("this passkey's counter went back: it may have been copied")
            }
        });
    }
    clear_attempts(&mut conn, &account).await?;
    Ok(factor)
}

/// Takes the account's row lock, so its confirms and removals run one at a time: without it, two
/// removals at once could each still see the other's factor and leave `has_second_factor` set
/// with none left.
async fn lock_account(conn: &mut PgConnection, account: &str) -> ApiResult<()> {
    sqlx::query("SELECT 1 FROM one_accounts WHERE id = $1 FOR UPDATE")
        .bind(account)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Keeps `one_accounts.has_second_factor`, which a team requiring a second factor reads.
async fn set_flag(conn: &mut PgConnection, account: &str, held: bool) -> ApiResult<()> {
    sqlx::query("UPDATE one_accounts SET has_second_factor = $2 WHERE id = $1")
        .bind(account)
        .bind(held)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    Ok(())
}

/// Marks the accounts that confirmed a factor before the flag existed (spec 044 decision 26a).
/// Idempotent; run at start.
///
/// # Errors
/// Storage failures.
pub(crate) async fn backfill_flag(pool: &PgPool) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE one_accounts SET has_second_factor = true
          WHERE NOT has_second_factor
            AND id IN (SELECT account_id FROM p_account.factors WHERE confirmed_at IS NOT NULL)",
    )
    .execute(pool)
    .await?
    .rows_affected())
}

/// Erases an account's factors and codes (the account is being deleted).
pub(crate) async fn erase(conn: &mut PgConnection, account: AccountId) -> ApiResult<()> {
    let account = account.to_string();
    for sql in [
        "DELETE FROM p_account.factors WHERE account_id = $1",
        "DELETE FROM p_account.recovery_codes WHERE account_id = $1",
        "DELETE FROM p_account.attempts WHERE account_id = $1",
        "DELETE FROM p_account.challenges WHERE account_id = $1",
    ] {
        sqlx::query(sql)
            .bind(&account)
            .execute(&mut *conn)
            .await
            .map_err(pg)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{SECRET_COLUMN, new_recovery_code, recovery_hash, secret_aad};

    #[test]
    fn recovery_codes_are_80_bits_in_groups_and_match_however_typed() {
        let code = new_recovery_code();
        assert_eq!(code.len(), 19, "{code}");
        assert_eq!(code.matches('-').count(), 3, "{code}");
        assert_ne!(code, new_recovery_code());
        let hash = recovery_hash("acc1", &code);
        assert_eq!(
            recovery_hash("acc1", &code.to_uppercase().replace('-', " ")),
            hash
        );
        assert_ne!(recovery_hash("acc2", &code), hash, "bound to the account");
        assert_eq!(hash.len(), 64);
    }

    #[test]
    fn the_declared_sealed_column_names_the_aad_the_secret_is_sealed_under() {
        let row = |column: &str| match column {
            "account_id" => Some("acc1".to_owned()),
            "id" => Some("f1".to_owned()),
            _ => None,
        };
        assert_eq!(
            SECRET_COLUMN.aad_for(row).as_deref(),
            Some(secret_aad("acc1", "f1").as_str())
        );
    }
}
