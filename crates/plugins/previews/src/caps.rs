//! Caps (spec 033 decision 21, A-H12-10): at most `max_active` previews of a project run,
//! and each instance's processes are held to the settings' size.
//!
//! - **The gate**: `previews.reconcile`'s `plan` asks [`admit`] before it makes anything.
//!   Under a lock per project, a group that holds a slot already (`admitted_at`) goes on. Another
//!   goes on while fewer than `max_active` of the project's groups hold one, and takes one;
//!   otherwise it is `limited` and the program ends. A group holds its slot until it is being
//!   destroyed, whatever its status: a `failed` one's instances may still run.
//! - **The next one**: a destroy that ends starts the project's oldest `limited` group again
//!   ([`admit_next`]), which goes through the gate like any other.
//! - **Sizes**: each process of an app or stack instance runs at most `size.replicas`
//!   replicas of at most `size.cpu_millis` and `size.memory_mib`. A process that names no CPU or
//!   memory gets the cap. An app without `processes` runs its one process, one replica, at the
//!   target's default size.
//! - The monthly budget waits for H24's metering (spec §8).

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_db::PgConnection;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::requests::{ReconcileRequest, start_reconcile};
use crate::settings::Size;
use crate::{Deps, store};

/// What the gate says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// It holds a slot: it goes on.
    Admitted,
    /// The project's slots are all held: `running` of them.
    Limited {
        /// How many of the project's groups hold one.
        running: i64,
    },
}

/// The gate, in the caller's transaction: `preview` holds one of `project_id`'s
/// `max_active` slots, or is `limited`.
///
/// # Errors
/// Storage failures.
pub async fn admit(
    conn: &mut PgConnection,
    project_id: &str,
    preview: &str,
    max_active: u32,
) -> Result<Admission, OneError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("previews.cap:{project_id}"))
        .execute(&mut *conn)
        .await
        .map_err(store::pg)?;
    let held: Option<bool> =
        sqlx::query_scalar("SELECT admitted_at IS NOT NULL FROM p_previews.previews WHERE id = $1")
            .bind(preview)
            .fetch_optional(&mut *conn)
            .await
            .map_err(store::pg)?;
    if held == Some(true) {
        return Ok(Admission::Admitted);
    }
    let running = running_besides(conn, project_id, Some(preview)).await?;
    if running >= i64::from(max_active) {
        sqlx::query(
            "UPDATE p_previews.previews SET status = 'limited', reason = NULL
              WHERE id = $1 AND status = 'creating'",
        )
        .bind(preview)
        .execute(&mut *conn)
        .await
        .map_err(store::pg)?;
        return Ok(Admission::Limited { running });
    }
    sqlx::query("UPDATE p_previews.previews SET admitted_at = now() WHERE id = $1")
        .bind(preview)
        .execute(&mut *conn)
        .await
        .map_err(store::pg)?;
    Ok(Admission::Admitted)
}

/// How many of `project_id`'s groups hold a slot.
///
/// # Errors
/// Storage failures.
pub async fn running(conn: &mut PgConnection, project_id: &str) -> Result<i64, OneError> {
    running_besides(conn, project_id, None).await
}

async fn running_besides(
    conn: &mut PgConnection,
    project_id: &str,
    besides: Option<&str>,
) -> Result<i64, OneError> {
    sqlx::query_scalar(
        "SELECT count(*) FROM p_previews.previews
          WHERE project_id = $1 AND id IS DISTINCT FROM $2 AND admitted_at IS NOT NULL
            AND status NOT IN ('limited', 'pending_approval', 'destroying', 'destroyed')",
    )
    .bind(project_id)
    .bind(besides)
    .fetch_one(&mut *conn)
    .await
    .map_err(store::pg)
}

/// A `limited` group, as [`admit_next`] starts it again.
#[derive(Debug, sqlx::FromRow)]
struct Waiting {
    id: String,
    workspace_id: String,
    project_id: String,
    ref_key: String,
    origin: String,
    trust: String,
    head_sha: Option<String>,
    head_ref: Option<String>,
    image: Option<String>,
    approved_sha: Option<String>,
    expires_at: OffsetDateTime,
}

/// Starts `project_id`'s oldest `limited` group again, as the platform: its reconcile
/// passes the gate once a slot is free. A trusted pull request's instances follow its head
/// branch; an untrusted one deploys only its approved head. The group's id, if one
/// was started.
///
/// # Errors
/// `NotConfigured` without programs; storage failures.
pub(crate) async fn admit_next(deps: &Deps, project_id: &str) -> Result<Option<String>, OneError> {
    let mut tx = deps.pool.begin().await.map_err(store::pg)?;
    let waiting: Option<Waiting> = sqlx::query_as(
        "SELECT id, workspace_id, project_id, ref_key, origin, trust, head_sha, head_ref, image,
                approved_sha, expires_at
           FROM p_previews.previews
          WHERE project_id = $1 AND status = 'limited'
            AND (trust = 'trusted' OR approved_sha = head_sha)
          ORDER BY created_at
          LIMIT 1
          FOR UPDATE SKIP LOCKED",
    )
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(store::pg)?;
    let Some(g) = waiting else {
        return Ok(None);
    };
    let workspace: WorkspaceId = g
        .workspace_id
        .parse()
        .map_err(|_| OneError::internal("a preview row's workspace is not a workspace id"))?;
    sqlx::query(
        "UPDATE p_previews.previews SET status = 'creating', reason = NULL
          WHERE id = $1 AND status = 'limited'",
    )
    .bind(&g.id)
    .execute(&mut *tx)
    .await
    .map_err(store::pg)?;
    let trusted = g.trust == "trusted";
    let commit = if trusted {
        g.head_sha.as_deref()
    } else {
        g.approved_sha.as_deref()
    };
    let source_branch = (g.origin == "pr" && trusted)
        .then_some(g.head_ref.as_deref())
        .flatten();
    start_reconcile(
        deps,
        &mut tx,
        &ReconcileRequest {
            workspace,
            preview: &g.id,
            project_id: &g.project_id,
            ref_key: &g.ref_key,
            commit,
            image: g.image.as_deref(),
            source_branch,
            expires_at: g.expires_at,
            principal: &Principal::System,
        },
    )
    .await?;
    crate::feedback::arm(deps, &mut tx, &g.id).await?;
    tx.commit().await.map_err(store::pg)?;
    Ok(Some(g.id))
}

/// Starts as many of `project_id`'s `limited` groups as it has free slots under `max_active`: after
/// a raise of `max_active`, or from the hourly `previews.expire`. How many started.
///
/// # Errors
/// Storage failures counting; a failure starting one is logged and ends the round.
pub(crate) async fn fill(
    deps: &Deps,
    project_id: &str,
    max_active: u32,
) -> Result<usize, OneError> {
    let running = {
        let mut conn = deps.pool.acquire().await.map_err(store::pg)?;
        running(&mut conn, project_id).await?
    };
    let free = i64::from(max_active).saturating_sub(running);
    let mut started = 0;
    for _ in 0..free {
        match admit_next(deps, project_id).await {
            Ok(Some(_)) => started += 1,
            Ok(None) => break,
            Err(error) => {
                tracing::warn!(project = %project_id, %error, "previews: admitting a limited preview");
                break;
            }
        }
    }
    Ok(started)
}

/// The processes of an app or stack `spec`, held to `size`; `None` when it names none.
#[must_use]
pub fn clamp(spec: &Value, size: &Size) -> Option<Value> {
    let processes = spec.get("processes")?.as_array()?;
    if processes.is_empty() {
        return None;
    }
    let held = |p: &Map<String, Value>, key: &str, cap: u32| {
        p.get(key)
            .and_then(Value::as_u64)
            .filter(|v| *v > 0)
            .map_or(u64::from(cap), |v| v.min(u64::from(cap)))
    };
    let clamped = processes
        .iter()
        .map(|p| {
            let Some(p) = p.as_object() else {
                return p.clone();
            };
            let mut out = p.clone();
            if let Some(replicas) = p.get("replicas").and_then(Value::as_u64) {
                out.insert(
                    "replicas".into(),
                    Value::from(replicas.min(u64::from(size.replicas))),
                );
            }
            out.insert(
                "cpu_millis".into(),
                Value::from(held(p, "cpu_millis", size.cpu_millis)),
            );
            out.insert(
                "memory_mib".into(),
                Value::from(held(p, "memory_mib", size.memory_mib)),
            );
            Value::Object(out)
        })
        .collect();
    Some(Value::Array(clamped))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::clamp;
    use crate::settings::Size;

    #[test]
    fn every_process_is_held_to_the_size() {
        let size = Size {
            replicas: 2,
            cpu_millis: 250,
            memory_mib: 256,
        };
        let spec = json!({ "image": "x", "processes": [
            { "name": "web", "replicas": 5, "cpu_millis": 2000, "memory_mib": 128,
              "ports": [{ "name": "http", "port": 8080 }] },
            { "name": "jobs" },
            { "name": "off", "replicas": 0, "cpu_millis": 0 },
        ] });
        assert_eq!(
            clamp(&spec, &size),
            Some(json!([
                { "name": "web", "replicas": 2, "cpu_millis": 250, "memory_mib": 128,
                  "ports": [{ "name": "http", "port": 8080 }] },
                { "name": "jobs", "cpu_millis": 250, "memory_mib": 256 },
                { "name": "off", "replicas": 0, "cpu_millis": 250, "memory_mib": 256 },
            ]))
        );
        assert_eq!(clamp(&json!({ "image": "x" }), &size), None);
        assert_eq!(clamp(&json!({ "processes": [] }), &size), None);
    }
}
