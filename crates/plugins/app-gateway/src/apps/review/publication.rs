//! A signed policy and its delivery are separate observations. Keep the
//! original version per reviewed release even after a later policy replaces
//! the route. An old controller must not be able to publish it again.
use super::{
    GatewayWish, OneError, Publisher, Scope, db_error, digest, enrollment, json, lock_gateways,
    to_json,
};
use sqlx::PgConnection;

fn changed() -> OneError {
    OneError::conflict("the reviewed App publication is no longer current")
}

impl Scope {
    fn pin(&self) -> Result<String, OneError> {
        digest(&json!([
            "one.app-publication.v1",
            self.gateway,
            self.route,
            self.release.environment_id,
            self.release.program,
            self.release.envelope,
            self.release.package
        ]))
    }

    /// The caller holds the gateway locks. Never return an old publication
    /// after a withdrawal or a route replacement, even with identical rights.
    pub(in crate::apps) async fn published(
        &self,
        conn: &mut PgConnection,
    ) -> Result<Option<u64>, OneError> {
        let r = &self.route;
        let row: Option<(i64, bool)> = sqlx::query_as(
            "SELECT p.version, EXISTS(
                SELECT 1 FROM p_app_gateway.apps a
                 WHERE a.gateway_id=p.gateway_id AND a.app_id=p.app_id AND a.environment=p.environment
                   AND a.release_pin=p.release_pin AND a.closed_at IS NULL AND a.proposed IS NULL
                   AND a.resource_id IS NOT DISTINCT FROM $5 AND a.host=$6 AND a.route=$7
                   AND a.access=$8 AND a.sign_in=$9 AND a.closed_paths=$10 AND a.check_paths=$11
                   AND a.rights=$12 AND a.rights_hash=$13)
             FROM p_app_gateway.publications p
             WHERE p.release_pin=$1 AND p.gateway_id=$2 AND p.app_id=$3 AND p.environment=$4",
        ).bind(self.pin()?).bind(&self.gateway).bind(&r.app.app).bind(&r.app.environment)
         .bind(&r.resource).bind(&r.host).bind(to_json(&r.upstream)?).bind(to_json(&r.access)?)
         .bind(to_json(&r.sign_in)?).bind(to_json(&r.closed_paths)?).bind(to_json(&r.check_paths)?)
         .bind(to_json(&r.rights)?).bind(ever_app_spec::hash_rights(&r.rights))
         .fetch_optional(&mut *conn).await.map_err(|e|db_error(&e))?;
        match row {
            None => Ok(None),
            Some((v, true)) if v > 0 => Ok(Some(u64::try_from(v).map_err(|_| changed())?)),
            Some(_) => Err(changed()),
        }
    }

    /// Called only in the transaction that signed and accepted the release.
    pub(in crate::apps) async fn record(
        &self,
        conn: &mut PgConnection,
        version: u64,
    ) -> Result<(), OneError> {
        let app = &self.route.app;
        let saved = sqlx::query(
            "WITH saved AS (
                 UPDATE p_app_gateway.apps SET release_pin=$1 WHERE gateway_id=$2 AND app_id=$3
                    AND environment=$4 AND closed_at IS NULL AND proposed IS NULL
                    RETURNING release_pin,gateway_id,app_id,environment)
             INSERT INTO p_app_gateway.publications (release_pin,gateway_id,app_id,environment,version)
             SELECT release_pin,gateway_id,app_id,environment,$5 FROM saved",
        ).bind(self.pin()?).bind(&self.gateway).bind(&app.app).bind(&app.environment)
         .bind(i64::try_from(version).map_err(|_|changed())?)
         .execute(conn).await.map_err(|e|db_error(&e))?;
        if saved.rows_affected() != 1 {
            return Err(changed());
        }
        Ok(())
    }
}

// Read the exact signed policy. Local administrator holds can suppress
// the App even when the route in the controller's table is unchanged.
async fn serves(
    conn: &mut PgConnection,
    scope: &Scope,
    wish: &GatewayWish,
    version: u64,
) -> Result<(), OneError> {
    use ever_app_policy::{PolicyExpected, SignedHead, read_policy};
    use ever_one_crypto::es256::Es256PublicKey;
    use serde_json::Value;
    let (head, signature): (Vec<u8>, Vec<u8>) = sqlx::query_as(
        "SELECT head,signature FROM p_app_gateway.policies WHERE gateway_id=$1 AND version=$2",
    )
    .bind(&wish.gateway)
    .bind(i64::try_from(version).map_err(|_| changed())?)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| db_error(&e))?
    .ok_or_else(changed)?;
    let named = crate::publish::parts_named(&head)?;
    let parts: Vec<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT digest,bytes FROM p_app_gateway.policy_parts WHERE gateway_id=$1 AND digest=ANY($2)",
    ).bind(&wish.gateway).bind(named)
     .fetch_all(&mut *conn).await.map_err(|e|db_error(&e))?;
    let owner: String = sqlx::query_scalar("SELECT owner FROM p_app_gateway.installation")
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| db_error(&e))?;
    let workspace = format!("wks_{}", wish.workspace);
    let read = read_policy(
        SignedHead {
            head: &head,
            signature: &signature,
            next_signature: None,
        },
        |hash| {
            parts
                .iter()
                .find(|(digest, _)| digest == hash)
                .map(|(_, bytes)| bytes.clone())
        },
        PolicyExpected {
            gateway: &wish.gateway,
            workspace: &workspace,
            owner: &owner,
            key: wish.policy_key.as_object().ok_or_else(changed)?,
            newer_than: 0,
        },
        |key, sig, bytes| {
            Es256PublicKey::from_jwk(&Value::Object(key.clone()))
                .is_some_and(|k| k.verifies(bytes, sig))
        },
        None,
    )
    .map_err(|_| changed())?;
    let policy = read.policy.document();
    let route = &scope.route;
    let mut matching = policy
        .apps
        .iter()
        .filter(|a| a.id == route.app.app && a.environment == route.app.environment);
    let entry = matching.next().ok_or_else(changed)?;
    if policy.version != version
        || matching.next().is_some()
        || !matches!(
            entry.state,
            None | Some(ever_app_policy::PolicyState::Ready)
        )
    {
        return Err(changed());
    }
    let expected = crate::document::AppRow {
        app: route.app.app.clone(),
        environment: route.app.environment.clone(),
        host: route.host.clone(),
        route: to_json(&route.upstream)?,
        access: to_json(&route.access)?,
        sign_in: to_json(&route.sign_in)?,
        closed_paths: to_json(&route.closed_paths)?,
        check_paths: to_json(&route.check_paths)?,
        told: entry.state.map(|_| "ready".to_owned()),
    }
    .entry()?;
    let expected: ever_app_policy::PolicyApp =
        serde_json::from_value(to_json(&expected)?).map_err(|_| changed())?;
    if *entry != expected {
        return Err(changed());
    }
    Ok(())
}

pub(in crate::apps) async fn confirmation(
    publisher: &Publisher,
    wish: &GatewayWish,
) -> Result<Option<u64>, OneError> {
    let scope = publisher.scope.as_ref().ok_or_else(changed)?;
    let route = &scope.route;
    scope.check(route, &wish.gateway)?;
    if route.app.workspace != wish.workspace || route.target != wish.target {
        return Err(changed());
    }
    let mut tx = publisher.pool.begin().await.map_err(|e| db_error(&e))?;
    lock_gateways(&mut tx, &route.app, Some(&scope.gateway)).await?;
    // A closure may have arrived after signing and before the next
    // policy. Its restriction applies immediately on the gateway.
    let closed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM p_app_gateway.local_changes
          WHERE gateway_id=$1 AND entry->'effect' @> $2::jsonb)",
    )
    .bind(&wish.gateway)
    .bind(json!({"action":"close","app":route.app.app,"environment":route.app.environment}))
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| db_error(&e))?;
    if closed {
        return Err(changed());
    }
    let receipt = scope.published(&mut tx).await?;
    let current = enrollment(&mut tx, wish).await?;
    if let Some(version) = receipt {
        let active: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM p_app_gateway.apps WHERE release_pin=$1
              AND (told_state IS NULL OR told_state='ready'))",
        )
        .bind(scope.pin()?)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_error(&e))?;
        if !active || current.version < version {
            return Err(changed());
        }
        serves(&mut tx, scope, wish, current.version).await?;
    }
    tx.commit().await.map_err(|e| db_error(&e))?;
    Ok(receipt)
}
