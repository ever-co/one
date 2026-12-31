//! Publishing apps at their gateway (the contract's `AppPublisher`, T16 part 3).
//!
//! An app is a row of `apps` at the gateway on its target. Each change of one signs the gateway's
//! next document ([`crate::publish::sign_next`]) in the same transaction, so a change is in a
//! document or not at all. An app is at one gateway of its workspace: one published on another
//! target leaves the gateway it was at, and takes along what a person agreed to.
//!
//! Rights (A-H67-28): what an app's document asks for beyond what a person agreed to is only
//! proposed. The old access stays in force, with the rights and hash that were agreed to; the rest
//! of the app can be published with those rights. A change to a sign-in method
//! that needs approval holds the new version off the route. An approved question
//! binds the verified release, gateway, exact route and previous rights.

pub(crate) mod review;

use ever_one_app_gateway_api::apps::{ReleaseReview, ReviewedApp};
use ever_one_approvals_api::ApprovalRecords;
use std::sync::Arc;

use async_trait::async_trait;
use ever_app_spec::{Right, hash_rights};
use ever_one_app_gateway_api::policy::{Access, DefaultAccess};
use ever_one_app_gateway_api::{AppPublisher, AppRef, AppRoute, AppState, Published};
use ever_one_core::{OneError, WorkspaceId};
use ever_one_programs::Starter;
use ever_one_secrets_api::{SecretsBackend, SecretsBackends};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use time::OffsetDateTime;
use tokio::sync::Notify;

use crate::publish::sign_next;
use crate::{keys, owner, program};

fn db_error(e: &sqlx::Error) -> OneError {
    OneError::internal(format!("app-gateway: the apps: {e}"))
}

fn shape_error(e: &serde_json::Error) -> OneError {
    OneError::internal(format!("app-gateway: an app's row: {e}"))
}

/// A contract value as the table keeps it.
fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, OneError> {
    serde_json::to_value(value).map_err(|e| shape_error(&e))
}

/// What is in force for an app: its access, the rights a person agreed to and their hash (none
/// for an app that was given nothing yet).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InForce {
    /// The contract's `Access`.
    pub access: Value,
    /// The rights agreed to.
    pub rights: Value,
    /// Their hash; none when nothing was agreed to yet.
    pub hash: Option<String>,
}

/// What waits for a person: the rights the document asks for, the hash of those that wait and a
/// sentence for each (the row's `proposed`), with the answer that says so.
pub type Waiting = (Value, Published);

/// What of `route` is in force when the app had `before` in force, and what waits.
///
/// # Errors
/// A row whose rights are not the contract's.
pub fn settle(
    route: &AppRoute,
    before: Option<InForce>,
    _approval: Option<&str>,
) -> Result<(InForce, Option<Waiting>), OneError> {
    let given: Option<Vec<Right>> = match &before {
        Some(InForce {
            rights,
            hash: Some(_),
            ..
        }) => Some(serde_json::from_value(rights.clone()).map_err(|e| shape_error(&e))?),
        _ => None,
    };
    let wanted = InForce {
        access: to_json(&route.access)?,
        rights: to_json(&route.rights)?,
        hash: Some(hash_rights(&route.rights)),
    };
    match Published::proposed(given.as_deref(), &route.rights) {
        Some(Published::Proposed { rights, wider }) => {
            let kept = match before {
                Some(before) => before,
                None => InForce {
                    access: to_json(&Access {
                        default: DefaultAccess::Invited,
                        ..Access::default()
                    })?,
                    rights: json!([]),
                    hash: None,
                },
            };
            let waits = json!({ "rights": wanted.rights, "hash": rights, "wider": wider });
            Ok((kept, Some((waits, Published::Proposed { rights, wider }))))
        }
        _ => Ok((wanted, None)),
    }
}

/// The gateway on `target` of `workspace`.
async fn gateway_on(
    conn: &mut PgConnection,
    workspace: WorkspaceId,
    target: &str,
) -> Result<String, OneError> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM p_app_gateway.gateways
         WHERE workspace_id = $1 AND target_id = $2 AND removed_at IS NULL",
    )
    .bind(workspace.to_string())
    .bind(target)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    found.ok_or_else(|| OneError::not_found(format!("a gateway on the target {target}")))
}

/// Locks `also` and the gateways where `app` has a row, in the order of their ids, before anything
/// of theirs changes: two changes of apps wait for each other's gateways in that one order, never
/// in a circle, and two publishes at one gateway one after the other (a host taken by both at once
/// is the second one's refusal, not a failed insert).
async fn lock_gateways(
    conn: &mut PgConnection,
    app: &AppRef,
    also: Option<&str>,
) -> Result<(), OneError> {
    sqlx::query(
        "SELECT id FROM p_app_gateway.gateways
         WHERE workspace_id = $1
           AND (id = $4 OR id IN (SELECT gateway_id FROM p_app_gateway.apps
                                  WHERE app_id = $2 AND environment = $3))
         ORDER BY id
         FOR UPDATE",
    )
    .bind(app.workspace.to_string())
    .bind(&app.app)
    .bind(&app.environment)
    .bind(also)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    Ok(())
}

/// Why `route`'s host cannot be its at `gateway`: another app's, in force or withdrawn and kept.
/// A withdrawn app's host whose keeping is over is freed first.
async fn host_taken(
    conn: &mut PgConnection,
    gateway: &str,
    route: &AppRoute,
) -> Result<Option<String>, OneError> {
    let app = &route.app;
    sqlx::query(
        "DELETE FROM p_app_gateway.apps
         WHERE gateway_id = $1 AND host = $2 AND closed_at IS NOT NULL AND keep_until <= now()
           AND (app_id, environment) <> ($3, $4)",
    )
    .bind(gateway)
    .bind(&route.host)
    .bind(&app.app)
    .bind(&app.environment)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let holder: Option<(String, String)> = sqlx::query_as(
        "SELECT app_id, environment FROM p_app_gateway.apps WHERE gateway_id = $1 AND host = $2",
    )
    .bind(gateway)
    .bind(&route.host)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    let taken =
        holder.is_some_and(|(id, environment)| id != app.app || environment != app.environment);
    Ok(taken.then(|| format!("{} is another app's host at this gateway", route.host)))
}

/// What a person agreed to for `app`: its row at `gateway`, else its newest at another gateway
/// of the workspace (an app that moved). The row is locked until the transaction ends.
async fn agreed(
    conn: &mut PgConnection,
    gateway: &str,
    app: &AppRef,
) -> Result<Option<InForce>, OneError> {
    let found: Option<(Value, Value, Option<String>)> = sqlx::query_as(
        "SELECT a.access, a.rights, a.rights_hash
         FROM p_app_gateway.apps AS a
         JOIN p_app_gateway.gateways AS g ON g.id = a.gateway_id
         WHERE g.workspace_id = $1 AND a.app_id = $2 AND a.environment = $3
         ORDER BY a.gateway_id = $4 DESC, a.updated_at DESC
         LIMIT 1
         FOR UPDATE OF a",
    )
    .bind(app.workspace.to_string())
    .bind(&app.app)
    .bind(&app.environment)
    .bind(gateway)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    Ok(found.map(|(access, rights, hash)| InForce {
        access,
        rights,
        hash,
    }))
}

/// The row of `route` at `gateway` as `in_force` and `waits` have it, open again if it was
/// withdrawn.
async fn keep_row(
    conn: &mut PgConnection,
    gateway: &str,
    route: &AppRoute,
    in_force: &InForce,
    waits: Option<&Value>,
) -> Result<(), OneError> {
    let app = &route.app;
    sqlx::query(
        "INSERT INTO p_app_gateway.apps
             (gateway_id, app_id, environment, resource_id, host, route, access, sign_in,
              closed_paths, check_paths, rights, rights_hash, proposed)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (gateway_id, app_id, environment) DO UPDATE SET
             resource_id = EXCLUDED.resource_id, host = EXCLUDED.host, route = EXCLUDED.route,
             access = EXCLUDED.access, sign_in = EXCLUDED.sign_in,
             closed_paths = EXCLUDED.closed_paths, check_paths = EXCLUDED.check_paths,
             rights = EXCLUDED.rights, rights_hash = EXCLUDED.rights_hash,
             proposed = EXCLUDED.proposed, release_pin = NULL, closed_at = NULL, keep_until = NULL,
             updated_at = now()",
    )
    .bind(gateway)
    .bind(&app.app)
    .bind(&app.environment)
    .bind(route.resource.as_deref())
    .bind(&route.host)
    .bind(to_json(&route.upstream)?)
    .bind(&in_force.access)
    .bind(to_json(&route.sign_in)?)
    .bind(to_json(&route.closed_paths)?)
    .bind(to_json(&route.check_paths)?)
    .bind(&in_force.rights)
    .bind(in_force.hash.as_deref())
    .bind(waits)
    .execute(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    Ok(())
}

/// Puts `route` into its gateway's document at `now`, and signs the document. See the module.
///
/// # Errors
/// No gateway on the route's target, a row that is not the contract's, the database's or the
/// policy key's.
pub async fn publish_in(
    conn: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    signing: &keys::Signing<'_>,
    route: &AppRoute,
    approval: Option<&str>,
    now: OffsetDateTime,
) -> Result<Published, OneError> {
    publish_scoped(conn, signing, route, approval, now, None).await
}

async fn publish_scoped(
    conn: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    signing: &keys::Signing<'_>,
    route: &AppRoute,
    approval: Option<&str>,
    now: OffsetDateTime,
    scope: Option<&review::Scope>,
) -> Result<Published, OneError> {
    let app = &route.app;
    let gateway = gateway_on(conn, app.workspace, &route.target).await?;
    lock_gateways(conn, app, Some(&gateway)).await?;
    if let Some(reason) = host_taken(conn, &gateway, route).await? {
        return Ok(Published::Refused { reason });
    }
    let before = agreed(conn, &gateway, app).await?;
    if let Some(scope) = scope {
        scope.check(route, &gateway)?;
        if let Some(version) = scope.published(conn).await? {
            return Ok(Published::Accepted { version });
        }
    }
    let (mut in_force, mut waiting) = settle(route, before.clone(), approval)?;
    if let Some((_, proposed)) = &waiting {
        if let Some(scope) = scope
            && scope.consume(approval, before.as_ref(), proposed).await?
        {
            in_force = InForce {
                access: to_json(&route.access)?,
                rights: to_json(&route.rights)?,
                hash: Some(hash_rights(&route.rights)),
            };
            waiting = None;
        } else if route.sign_in.mode != ever_one_app_gateway_api::SignInMode::Identity {
            return Ok(proposed.clone());
        }
    }
    let waits = waiting.as_ref().map(|(waits, _)| waits);
    keep_row(conn, &gateway, route, &in_force, waits).await?;
    // It is at this gateway now, and at no other.
    let left: Vec<String> = sqlx::query_scalar(
        "UPDATE p_app_gateway.apps AS a
         SET closed_at = now(), keep_until = now(), updated_at = now()
         FROM p_app_gateway.gateways AS g
         WHERE a.gateway_id = g.id AND g.workspace_id = $1 AND a.app_id = $2
           AND a.environment = $3 AND a.gateway_id <> $4 AND a.closed_at IS NULL
         RETURNING a.gateway_id",
    )
    .bind(app.workspace.to_string())
    .bind(&app.app)
    .bind(&app.environment)
    .bind(&gateway)
    .fetch_all(&mut **conn)
    .await
    .map_err(|e| db_error(&e))?;
    let owner = owner::of(conn).await?;
    let signed = sign_next(conn, signing, &gateway, &owner, now).await?;
    signed_anew(conn, signing, left, now).await?;
    if let Some(scope) = scope
        && waiting.is_none()
    {
        scope.record(conn, signed.version).await?;
    }
    Ok(match waiting {
        Some((_, proposed)) => proposed,
        None => Published::Accepted {
            version: signed.version,
        },
    })
}

/// Takes `app` out of its gateway's document at `now`; its row (its host, and later its grants)
/// is kept `keep_days`.
///
/// # Errors
/// The database's or the policy key's.
pub async fn withdraw_in(
    conn: &mut PgConnection,
    signing: &keys::Signing<'_>,
    app: &AppRef,
    keep_days: u16,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    lock_gateways(conn, app, None).await?;
    let gateways: Vec<String> = sqlx::query_scalar(
        "UPDATE p_app_gateway.apps AS a
         SET closed_at = now(), keep_until = now() + make_interval(days => $4),
             updated_at = now()
         FROM p_app_gateway.gateways AS g
         WHERE a.gateway_id = g.id AND g.workspace_id = $1 AND a.app_id = $2
           AND a.environment = $3 AND a.closed_at IS NULL
         RETURNING a.gateway_id",
    )
    .bind(app.workspace.to_string())
    .bind(&app.app)
    .bind(&app.environment)
    .bind(i32::from(keep_days))
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    signed_anew(conn, signing, gateways, now).await
}

/// Tells the gateway of `app` its state at `now`. A state it was told before changes nothing.
///
/// # Errors
/// The database's or the policy key's.
pub async fn told_in(
    conn: &mut PgConnection,
    signing: &keys::Signing<'_>,
    app: &AppRef,
    state: AppState,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    let state = to_json(&state)?;
    lock_gateways(conn, app, None).await?;
    let gateways: Vec<String> = sqlx::query_scalar(
        "UPDATE p_app_gateway.apps AS a SET told_state = $4, updated_at = now()
         FROM p_app_gateway.gateways AS g
         WHERE a.gateway_id = g.id AND g.workspace_id = $1 AND a.app_id = $2
           AND a.environment = $3 AND a.closed_at IS NULL
           AND a.told_state IS DISTINCT FROM $4
         RETURNING a.gateway_id",
    )
    .bind(app.workspace.to_string())
    .bind(&app.app)
    .bind(&app.environment)
    .bind(state.as_str())
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?;
    signed_anew(conn, signing, gateways, now).await
}

/// The next document of each of `gateways`, once each.
async fn signed_anew(
    conn: &mut PgConnection,
    signing: &keys::Signing<'_>,
    mut gateways: Vec<String>,
    now: OffsetDateTime,
) -> Result<(), OneError> {
    gateways.sort();
    gateways.dedup();
    if gateways.is_empty() {
        return Ok(());
    }
    let owner = owner::of(conn).await?;
    for gateway in &gateways {
        sign_next(conn, signing, gateway, &owner, now).await?;
    }
    Ok(())
}

/// Tries of a change whose workspace key changed meanwhile ([`keys::Signing::stale`]): the
/// second reads it anew.
const TRIES: u32 = 2;

/// A change of the publisher's: the key it signs with, read before its transaction, and the
/// transaction.
struct Change {
    backend: Arc<dyn SecretsBackend>,
    ready: Option<keys::Ready>,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
}

/// The publisher the plugin installs: each call in a transaction of its own, with the policy key
/// in the secrets backend of H09. The workspace's key is read before the transaction
/// ([`keys::Keys::ready`]), so the transaction calls nothing outside the database but the
/// backend's `set` of a workspace's first key. Each gateway a change signed for gets the program
/// `app-gateway.publish` ([`program`]), started in that transaction, and a document it signed
/// wakes the link's held questions (`signed`).
#[derive(Clone)]
pub struct Publisher {
    records: ApprovalRecords,
    probes: ever_one_app_gateway_link::probe::ProbeHub,
    scope: Option<review::Scope>,
    pool: PgPool,
    backends: SecretsBackends,
    keys: Arc<keys::Keys>,
    signed: Arc<Notify>,
    starter: Option<Starter>,
}

impl Publisher {
    pub(crate) fn with_probes(
        mut self,
        probes: ever_one_app_gateway_link::probe::ProbeHub,
    ) -> Self {
        self.probes = probes;
        self
    }

    pub(crate) fn with_records(mut self, records: ApprovalRecords) -> Self {
        self.records = records;
        self
    }

    /// The publisher on `pool`, its keys' private halves in `backends`, waking `signed`, starting
    /// its programs with `starter` (none: the gateways only ask by themselves).
    #[must_use]
    pub fn new(
        pool: PgPool,
        backends: SecretsBackends,
        signed: Arc<Notify>,
        starter: Option<Starter>,
    ) -> Self {
        Self {
            pool,
            backends,
            keys: Arc::default(),
            scope: None,
            records: ApprovalRecords::default(),
            probes: ever_one_app_gateway_link::probe::ProbeHub::default(),
            signed,
            starter,
        }
    }

    /// The backend and the key of `workspace`, read on a connection of their own, and the
    /// transaction the change runs in.
    async fn begin(&self, workspace: WorkspaceId) -> Result<Change, OneError> {
        let backend = keys::backend(&self.backends)?;
        let mut conn = self.pool.acquire().await.map_err(|e| db_error(&e))?;
        let ready = self
            .keys
            .ready(&mut conn, backend.as_ref(), workspace)
            .await?;
        drop(conn);
        let tx = self.pool.begin().await.map_err(|e| db_error(&e))?;
        Ok(Change { backend, ready, tx })
    }

    /// The change is in: its programs start with it, and the questions held for a newer
    /// document look again.
    async fn commit(
        &self,
        mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
        workspace: WorkspaceId,
        signing: &keys::Signing<'_>,
    ) -> Result<(), OneError> {
        if let Some(starter) = &self.starter {
            program::start(starter, &mut tx, workspace, &signing.signed()).await?;
        }
        tx.commit().await.map_err(|e| db_error(&e))?;
        self.signed.notify_waiters();
        Ok(())
    }

    /// A change failed at its `tries`th try: rolled back, then the private half it made and did
    /// not keep removed. Whether to run it again: its workspace key changed meanwhile, the first
    /// time.
    async fn again(
        tx: sqlx::Transaction<'static, sqlx::Postgres>,
        signing: &keys::Signing<'_>,
        tries: u32,
    ) -> bool {
        if let Err(error) = tx.rollback().await {
            tracing::warn!(%error, "app-gateway: a change that failed was not rolled back");
        }
        signing.tidy().await;
        signing.stale() && tries < TRIES
    }
}

#[async_trait]
impl AppPublisher for Publisher {
    async fn review(
        &self,
        route: &AppRoute,
        release: ReleaseReview,
    ) -> Result<ReviewedApp, OneError> {
        review::bind(self, route, release).await
    }

    async fn private_confirmation(
        &self,
        wish: &ever_one_app_gateway_api::GatewayWish,
    ) -> Result<Option<u64>, OneError> {
        review::confirmation(self, wish).await
    }

    async fn private_probes(
        &self,
        wish: &ever_one_app_gateway_api::GatewayWish,
    ) -> Result<ever_one_app_gateway_api::AppProbes, OneError> {
        review::probes(self, wish).await
    }

    async fn publish(
        &self,
        route: &AppRoute,
        approval: Option<&str>,
    ) -> Result<Published, OneError> {
        let mut tries = 0;
        loop {
            tries += 1;
            let mut change = self.begin(route.app.workspace).await?;
            let signing = keys::Signing::new(change.backend.as_ref(), change.ready.take());
            let now = OffsetDateTime::now_utc();
            match publish_scoped(
                &mut change.tx,
                &signing,
                route,
                approval,
                now,
                self.scope.as_ref(),
            )
            .await
            {
                Ok(published) => {
                    self.commit(change.tx, route.app.workspace, &signing)
                        .await?;
                    return Ok(published);
                }
                Err(error) => {
                    if !Self::again(change.tx, &signing, tries).await {
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn withdraw(&self, app: &AppRef, keep_days: u16) -> Result<(), OneError> {
        if self.scope.is_some() {
            return Err(OneError::Forbidden(
                "a reviewed release may only publish its bound route".into(),
            ));
        }
        let mut tries = 0;
        loop {
            tries += 1;
            let mut change = self.begin(app.workspace).await?;
            let signing = keys::Signing::new(change.backend.as_ref(), change.ready.take());
            let now = OffsetDateTime::now_utc();
            match withdraw_in(&mut change.tx, &signing, app, keep_days, now).await {
                Ok(()) => return self.commit(change.tx, app.workspace, &signing).await,
                Err(error) => {
                    if !Self::again(change.tx, &signing, tries).await {
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn told(&self, app: &AppRef, state: AppState) -> Result<(), OneError> {
        if self.scope.is_some() {
            return Err(OneError::Forbidden(
                "a reviewed release may only publish its bound route".into(),
            ));
        }
        let mut tries = 0;
        loop {
            tries += 1;
            let mut change = self.begin(app.workspace).await?;
            let signing = keys::Signing::new(change.backend.as_ref(), change.ready.take());
            let now = OffsetDateTime::now_utc();
            match told_in(&mut change.tx, &signing, app, state, now).await {
                Ok(()) => return self.commit(change.tx, app.workspace, &signing).await,
                Err(error) => {
                    if !Self::again(change.tx, &signing, tries).await {
                        return Err(error);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
