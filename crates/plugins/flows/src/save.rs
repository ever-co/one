//! `flows.save` and `flows.import`: a version only when the canonical document changed, the
//! trigger rows rebuilt from it, and a webhook trigger's hook (its secret shown once).

use std::collections::BTreeSet;

use ever_one_core::{OneError, WorkspaceId};
use ever_one_flow_api::trigger::TriggerSource;
use ever_one_flow_api::{Document, Problem, doc};
use ever_one_plugin_api::ActionContext;
use serde_json::{Value, json};
use sqlx::Row;

use crate::store::{self, pg};
use crate::{Deps, errors, ids};

/// What a save asks for.
#[derive(Debug, Clone)]
pub(crate) struct SaveInput {
    /// The workflow to save a new version of; `None` creates one.
    pub(crate) workflow: Option<String>,
    /// The document, parsed.
    pub(crate) document: Document,
    /// The project a new workflow belongs to.
    pub(crate) project: Option<String>,
    /// A new workflow starts paused.
    pub(crate) paused: bool,
    /// Save a new version even when the document is unchanged, held to this saver's rights (a
    /// workflow whose saver lost access is taken over this way).
    pub(crate) take_over: bool,
}

/// Reads the document of an input: `document` (an object) or `text` (JSON or YAML), not both.
///
/// # Errors
/// `invalid_input` without exactly one of them; `document_invalid` with the parse problems.
pub(crate) fn document_of(input: &Value) -> Result<Document, OneError> {
    match (
        input.get("document"),
        input.get("text").and_then(Value::as_str),
    ) {
        (Some(value), None) => doc::from_value(value).map_err(|p| errors::document(&p)),
        (None, Some(text)) => doc::parse(text).map_err(|p| errors::document(&p)),
        _ => Err(errors::invalid(
            "give the workflow as `document` (an object) or `text` (JSON or YAML), not both",
        )),
    }
}

/// The kinds a document uses, as a version stores them (`step:<id>`, `trigger:<id>`).
fn kinds_of(document: &Document) -> Vec<String> {
    document
        .step_kinds()
        .into_iter()
        .map(|k| format!("step:{k}"))
        .chain(
            document
                .trigger_kinds()
                .into_iter()
                .map(|k| format!("trigger:{k}")),
        )
        .collect()
}

/// The permissions a document's steps need (what its runs will do with the saver's rights), and
/// those its `run_workflow` steps need for what they give their children.
async fn permissions_of(
    deps: &Deps,
    workspace: WorkspaceId,
    document: &Document,
) -> Result<Vec<String>, OneError> {
    let mut out: Vec<String> = document
        .steps
        .values()
        .filter_map(|s| deps.steps.get(&s.kind))
        .map(|k| k.spec.permission.to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    for (_, need) in crate::reach::child_needs(deps, workspace, document).await? {
        out.push(need.permission.to_owned());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// A new hook secret: `wfs_` and 32 random bytes in hex.
pub(crate) fn new_secret() -> String {
    let bytes: [u8; 32] = rand::random();
    format!("wfs_{}", hex::encode(bytes))
}

/// Each `run_workflow` step of `document` (a new version of `workflow`) that leads back to
/// `workflow`, directly or through the workflows it runs: such a run would queue behind its own
/// ancestor.
async fn cycles(
    deps: &Deps,
    workspace: WorkspaceId,
    workflow: &str,
    document: &Document,
) -> Result<Vec<Problem>, OneError> {
    let mut found = Vec::new();
    for (id, step) in &document.steps {
        let Some(target) = (step.kind == "run_workflow")
            .then(|| step.with.get("workflow").and_then(Value::as_str))
            .flatten()
        else {
            continue;
        };
        let mut seen = BTreeSet::new();
        let mut queue = vec![(target.to_owned(), 1_u32)];
        while let Some((here, depth)) = queue.pop() {
            if here == workflow {
                found.push(
                    Problem::new(
                        "cycle",
                        format!("/steps/{id}/with/workflow"),
                        format!(
                            "`{target}` leads back to this workflow; a workflow never runs itself, directly or through another"
                        ),
                    )
                    .at_step(id.clone()),
                );
                break;
            }
            if depth > crate::run::MAX_DEPTH || !seen.insert(here.clone()) {
                continue;
            }
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            let Ok(next) = store::live_workflow(&mut conn, workspace, &here).await else {
                continue;
            };
            drop(conn);
            let Some(version) =
                crate::runs::version_row(&deps.pool, &here, next.current_version).await?
            else {
                continue;
            };
            for below in version.document.steps.values() {
                if below.kind == "run_workflow"
                    && let Some(child) = below.with.get("workflow").and_then(Value::as_str)
                {
                    queue.push((child.to_owned(), depth + 1));
                }
            }
        }
    }
    Ok(found)
}

/// The AAD a hook's secret is sealed under (also in the plugin's `sealed_columns`).
pub(crate) fn hook_aad(id: &str) -> String {
    format!("flows:hook:{id}")
}

/// Validates and saves; answers the workflow, its version, whether it changed, and for each hook
/// this save created its address and where its secret is revealed once (never the secret).
///
/// # Errors
/// `document_invalid` with every problem; not found for another workspace's workflow;
/// `workflow_deleted`; storage failures.
#[allow(
    clippy::too_many_lines,
    reason = "one transaction: the lookup, the version, the triggers, the event"
)]
pub(crate) async fn save(
    deps: &Deps,
    cx: &ActionContext,
    input: SaveInput,
) -> Result<Value, OneError> {
    let mut problems =
        crate::check::problems(deps, &cx.principal, cx.workspace, &input.document).await?;
    if let Some(id) = &input.workflow {
        problems.extend(cycles(deps, cx.workspace, id, &input.document).await?);
    }
    if !problems.is_empty() {
        return Err(errors::document(&problems));
    }
    let account = cx
        .principal
        .account()
        .ok_or_else(|| OneError::forbidden("sign in required"))?
        .to_string();
    let canonical = input.document.to_value();
    let hash = input.document.hash();
    let kinds = kinds_of(&input.document);
    let permissions = permissions_of(deps, cx.workspace, &input.document).await?;
    // What a run of this version is held to: of the saver's permissions now (a key's scopes
    // applied), only those its steps need; the sign-in method they satisfied, and
    // whether they saved from a team's SSO. A kind whose code invokes an action declares that
    // action's permission as its own.
    let granted: Vec<String> = crate::check::permissions_of(deps, &cx.principal, cx.workspace)
        .await?
        .into_iter()
        .filter(|held| permissions.contains(held))
        .collect();
    let sign_in_method = deps
        .tenancy
        .satisfied_method(&cx.principal, cx.workspace)
        .await?;
    let team_sso = cx.principal.team_sso();
    // A version saved with an API key runs only while the key works.
    let saved_with_key = match &cx.principal {
        ever_one_core::Principal::ApiKey { key, .. } => Some(key.clone()),
        _ => None,
    };

    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let (id, previous, created) = if let Some(id) = &input.workflow {
        if !ids::valid(id, ids::WORKFLOW) {
            return Err(OneError::not_found(format!("workflow `{id}`")));
        }
        let row = sqlx::query(
            "SELECT w.current_version, w.deleted_at IS NOT NULL AS deleted, v.hash
                   FROM p_flows.workflows w
                   LEFT JOIN p_flows.versions v
                          ON v.workflow_id = w.id AND v.version = w.current_version
                  WHERE w.id = $1 AND w.workspace_id = $2
                    FOR UPDATE OF w",
        )
        .bind(id)
        .bind(cx.workspace.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(pg)?
        .ok_or_else(|| OneError::not_found(format!("workflow `{id}`")))?;
        if row.try_get::<bool, _>("deleted").map_err(pg)? {
            return Err(errors::refuse(
                errors::Reason::Deleted,
                &format!("workflow `{id}` was deleted"),
            ));
        }
        let current: i32 = row.try_get("current_version").map_err(pg)?;
        let current_hash: Option<String> = row.try_get("hash").map_err(pg)?;
        if current_hash.as_deref() == Some(hash.as_str()) && !input.take_over {
            // The same document: no version, nothing to tell (unless it is taken over).
            tx.rollback().await.map_err(pg)?;
            let mut conn = deps.pool.acquire().await.map_err(pg)?;
            let workflow = store::live_workflow(&mut conn, cx.workspace, id).await?;
            return Ok(json!({
                "workflow": store::view(deps, &workflow),
                "version": current,
                "changed": false,
                "hooks": [],
            }));
        }
        (id.clone(), current, false)
    } else {
        let id = ids::workflow();
        sqlx::query(
            "INSERT INTO p_flows.workflows
                        (id, workspace_id, project_id, name, state, saved_by, created_by)
                 VALUES ($1, $2, $3, $4, $5, $6, $6)",
        )
        .bind(&id)
        .bind(cx.workspace.to_string())
        .bind(&input.project)
        .bind(&input.document.name)
        .bind(if input.paused { "paused" } else { "active" })
        .bind(&account)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        (id, 0, true)
    };
    let version = previous + 1;
    sqlx::query(
        "INSERT INTO p_flows.versions
                (workflow_id, version, document, hash, kinds, permissions, saved_by,
                 granted, sign_in_method, team_sso, saved_with_key)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(&id)
    .bind(version)
    .bind(&canonical)
    .bind(&hash)
    .bind(&kinds)
    .bind(&permissions)
    .bind(&account)
    .bind(&granted)
    .bind(&sign_in_method)
    .bind(team_sso)
    .bind(&saved_with_key)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    sqlx::query(
        "UPDATE p_flows.workflows
            SET name = $2, current_version = $3, saved_by = $4, saved_at = now()
          WHERE id = $1",
    )
    .bind(&id)
    .bind(&input.document.name)
    .bind(version)
    .bind(&account)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let shown =
        rebuild_triggers(deps, &mut tx, cx.workspace, &id, &input.document, &account).await?;
    store::announce(
        &mut tx,
        cx.workspace,
        "flows.saved",
        json!({ "id": id, "version": version, "at": store::ts(Some(time::OffsetDateTime::now_utc())) }),
    )
    .await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        if created {
            "flows.create"
        } else {
            "flows.save"
        },
        &id,
        json!({ "version": version, "hash": hash, "kinds": kinds, "hooks_created": shown.len(), "take_over": input.take_over }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;

    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let workflow = store::live_workflow(&mut conn, cx.workspace, &id).await?;
    Ok(json!({
        "workflow": store::view(deps, &workflow),
        "version": version,
        "changed": true,
        "created": created,
        "hooks": shown,
    }))
}

/// The next time schedule trigger `idx` fires: the time it kept when it was saved before with the
/// same expression and zone (`saved`), else the first after `now`.
fn next_fire(
    saved: &[(i32, String, Option<String>, Option<time::OffsetDateTime>)],
    idx: i32,
    cron: &str,
    zone: Option<&str>,
    now: time::OffsetDateTime,
) -> Option<time::OffsetDateTime> {
    match saved
        .iter()
        .find(|(i, c, z, _)| *i == idx && c == cron && z.as_deref() == zone)
    {
        Some((.., kept)) => *kept,
        None => crate::schedule::first_after(cron, zone, now),
    }
}

/// Makes the hook of `workflow`'s webhook trigger `idx`, made by `account` (the only one shown its
/// secret), with a new secret kept sealed; answers its id.
async fn new_hook(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    workflow: &str,
    idx: i32,
    account: &str,
) -> Result<String, OneError> {
    let id = ids::hook();
    let sealed = deps
        .sealer
        .seal_str(&new_secret(), &hook_aad(&id))
        .map_err(|e| OneError::Internal(format!("sealing a hook secret: {e}")))?;
    sqlx::query(
        "INSERT INTO p_flows.hooks
                (id, workflow_id, trigger_idx, workspace_id, secret_sealed, created_by)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&id)
    .bind(workflow)
    .bind(idx)
    .bind(workspace.to_string())
    .bind(&sealed)
    .bind(account)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(id)
}

/// A trigger row as a save removes it: its place, its key (`trigger_key`) and since when it
/// listened.
type Listened = (i32, String, Option<time::OffsetDateTime>);

/// Removes `workflow`'s trigger rows, answering each one's place, key and `listening_since`, in
/// order, so a trigger saved again as it was keeps listening since then: an event committed
/// before the save and brought late, or waiting in its workspace's inbox, still starts its run.
async fn remove_triggers(
    tx: &mut sqlx::PgConnection,
    workflow: &str,
) -> Result<Vec<Listened>, OneError> {
    let mut removed: Vec<Listened> = sqlx::query_as(
        "DELETE FROM p_flows.triggers WHERE workflow_id = $1
         RETURNING idx, trigger_key, listening_since",
    )
    .bind(workflow)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    removed.sort_by_key(|(idx, ..)| *idx);
    Ok(removed)
}

/// The place and the time kept of each trigger the save made (`made`: place and key, in order)
/// whose identity one it removed had ([`crate::triggers::identities`]: its key, its kind and
/// filter, and its place among the triggers of that key), as that one's time, even NULL (a row an
/// older server wrote during a rolling deploy; it listens since its workflow
/// was created). Any other listens from this save on. Kind and filter
/// decide which events a trigger matches; its hold, its debounce and its place among the other
/// triggers decide only what a match does, so a change to them keeps the time. The same identity
/// remembers its deliveries and its runs' keys, so a trigger that keeps its time never takes an
/// event it took before again.
fn kept(listened: &[Listened], made: &[(i32, String)]) -> Vec<(i32, Option<time::OffsetDateTime>)> {
    let was = crate::triggers::identities(listened.iter().map(|(_, key, _)| ("", key.as_str())));
    let now = crate::triggers::identities(made.iter().map(|(_, key)| ("", key.as_str())));
    made.iter()
        .zip(now)
        .filter_map(|((idx, key), n)| {
            listened
                .iter()
                .zip(&was)
                .find(|((_, was_key, _), was_n)| was_key == key && **was_n == n)
                .map(|((.., since), _)| (*idx, *since))
        })
        .collect()
}

/// Gives each trigger the save made (`made`: place and key, in order) the time [`kept`] keeps for
/// it; any other keeps the time of this save.
async fn keep_times(
    tx: &mut sqlx::PgConnection,
    workflow: &str,
    listened: &[Listened],
    made: &[(i32, String)],
) -> Result<(), OneError> {
    let (places, times): (Vec<i32>, Vec<Option<time::OffsetDateTime>>) =
        kept(listened, made).into_iter().unzip();
    if places.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE p_flows.triggers t SET listening_since = k.since
           FROM unnest($2::int[], $3::timestamptz[]) AS k(idx, since)
          WHERE t.workflow_id = $1 AND t.idx = k.idx",
    )
    .bind(workflow)
    .bind(&places)
    .bind(&times)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    Ok(())
}

/// Replaces a workflow's trigger rows with the document's, keeps the hook of each webhook trigger
/// that still is one, creates the missing ones (made by `account`, the only one shown their
/// secret) and removes the rest. Answers where to fetch each new hook's secret. A trigger listens
/// from this save on (`listening_since`, the time the save's transaction began), unless one of
/// the same identity was there ([`kept`]): it keeps that one's time.
async fn rebuild_triggers(
    deps: &Deps,
    tx: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    workflow: &str,
    document: &Document,
    account: &str,
) -> Result<Vec<Value>, OneError> {
    // A schedule saved again unchanged keeps its next time, so a save never skips (or repeats) a
    // time that is due and not fired yet.
    let schedules: Vec<(i32, String, Option<String>, Option<time::OffsetDateTime>)> =
        sqlx::query_as(
            "SELECT idx, cron, timezone, next_fire_at FROM p_flows.triggers
          WHERE workflow_id = $1 AND cron IS NOT NULL",
        )
        .bind(workflow)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
    let now = deps.starter.now();
    let listened = remove_triggers(tx, workflow).await?;
    let existing: Vec<(i32, String)> =
        sqlx::query("SELECT trigger_idx, id FROM p_flows.hooks WHERE workflow_id = $1")
            .bind(workflow)
            .fetch_all(&mut *tx)
            .await
            .map_err(pg)?
            .iter()
            .map(|r| Ok((r.try_get("trigger_idx")?, r.try_get("id")?)))
            .collect::<Result<_, sqlx::Error>>()
            .map_err(pg)?;
    let mut shown = Vec::new();
    let mut webhooks = Vec::new();
    let mut made: Vec<(i32, String)> = Vec::new();
    for (index, trigger) in document.triggers.iter().enumerate() {
        let idx = i32::try_from(index).map_err(|_| errors::invalid("too many triggers"))?;
        let Some(kind) = deps.triggers.get(&trigger.kind) else {
            // The validator refuses an unknown kind; nothing to store for one.
            continue;
        };
        let event_types: Vec<String> = match kind.spec.source {
            TriggerSource::Event { types } => types.iter().map(|t| (*t).to_owned()).collect(),
            _ => Vec::new(),
        };
        let debounce = trigger.debounce.map_or(
            kind.spec.debounce,
            ever_one_flow_api::doc::DurationText::duration,
        );
        let debounce_ms = i64::try_from(debounce.as_millis()).unwrap_or(i64::MAX);
        let hook = if kind.spec.source == TriggerSource::Webhook {
            webhooks.push(idx);
            if let Some((_, id)) = existing.iter().find(|(i, _)| *i == idx) {
                Some(id.clone())
            } else {
                let id = new_hook(deps, tx, workspace, workflow, idx, account).await?;
                // The secret is never in an action's answer (the assistant and MCP clients keep
                // answers and pass them to a model): it is revealed once, over REST only.
                shown.push(json!({
                    "id": id,
                    "trigger": idx,
                    "address": crate::hooks::address(&id),
                    "reveal": crate::hooks::reveal_at(workflow, &id),
                }));
                Some(id)
            }
        } else {
            None
        };
        let schedule = (kind.spec.source == TriggerSource::Schedule)
            .then(|| crate::schedule::of_filter(&trigger.filter))
            .flatten();
        let next_fire_at = schedule
            .as_ref()
            .and_then(|(cron, zone)| next_fire(&schedules, idx, cron, zone.as_deref(), now));
        let (cron, timezone) = schedule.unzip();
        let key: String = sqlx::query_scalar(
            "INSERT INTO p_flows.triggers
                    (workflow_id, idx, workspace_id, kind, event_types, filter, debounce_ms, hold_rule, hook_id,
                     cron, timezone, next_fire_at, listening_since)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, now())
             RETURNING trigger_key",
        )
        .bind(workflow)
        .bind(idx)
        .bind(workspace.to_string())
        .bind(&trigger.kind)
        .bind(&event_types)
        .bind(Value::Object(trigger.filter.clone()))
        .bind(debounce_ms)
        .bind(trigger.hold.map(|h| match h {
            ever_one_flow_api::HoldRule::Release => "release",
            ever_one_flow_api::HoldRule::Drop => "drop",
        }))
        .bind(&hook)
        .bind(&cron)
        .bind(timezone.flatten())
        .bind(next_fire_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(pg)?;
        made.push((idx, key));
    }
    keep_times(tx, workflow, &listened, &made).await?;
    // A hook whose trigger is no longer a webhook is removed with its secret.
    sqlx::query("DELETE FROM p_flows.hooks WHERE workflow_id = $1 AND NOT (trigger_idx = ANY($2))")
        .bind(workflow)
        .bind(&webhooks)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    Ok(shown)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_document_comes_as_an_object_or_as_text_never_both() {
        let doc =
            json!({ "schema": "ever-flow/v1", "name": "n", "steps": { "a": { "kind": "x" } } });
        assert!(super::document_of(&json!({ "document": doc })).is_ok());
        let text = serde_json::to_string(&doc).unwrap();
        assert!(super::document_of(&json!({ "text": text })).is_ok());
        assert!(
            super::document_of(
                &json!({ "text": "schema: ever-flow/v1\nname: n\nsteps: { a: { kind: x } }\n" })
            )
            .is_ok()
        );
        assert!(super::document_of(&json!({})).is_err());
        assert!(super::document_of(&json!({ "document": doc, "text": text })).is_err());
        let err = super::document_of(&json!({ "document": { "name": 1 } })).unwrap_err();
        assert!(
            err.to_string().starts_with("invalid: document_invalid: "),
            "{err}"
        );
    }

    #[test]
    fn secrets_are_long_random_and_never_repeat() {
        let (a, b) = (super::new_secret(), super::new_secret());
        assert!(a.starts_with("wfs_") && a.len() == 68);
        assert_ne!(a, b);
        assert_eq!(super::hook_aad("wfh_1"), "flows:hook:wfh_1");
    }
}
