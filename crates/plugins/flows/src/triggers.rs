//! Event triggers (spec 082 / H61 plan §7.1): the durable consumer `flows.triggers`,
//! the debounce buckets and the program `flows.fire`.
//!
//! For each committed event of a type a registered event kind listens to, the consumer asks the
//! kind for the event's workspace and only records the event in that workspace's inbox, when one
//! of its active workflows listens (one statement, no lock; [`crate::inbox`]). The
//! workspace's `flows.inbox` program takes its events in order ([`take`]): it reads the trigger
//! rows of the workspace's active workflows that listen to the type (one indexed query), and asks
//! the kind whether each row's filter (its
//! placeholders filled with the workflow's input defaults and the workspace) fires. A firing
//! keeps only the fields the kind declares, each of its declared type and at most 32 KiB (else the
//! event is refused, `invalid_field`), and is remembered per event and trigger identity
//! (`p_flows.trigger_deliveries`; [`identities`]: the trigger's kind and filter, and its place
//! among its workflow's triggers of that kind and filter), so an event delivered again changes
//! nothing, wherever a save moved its trigger since (by place alone, it would run again). Then,
//! in one transaction:
//!
//! 1. **Hold:** a holdable kind's subject that a provider holds now is dropped (a run recorded
//!    `skipped`, `held`) or kept for later (`release`, the default): its bucket waits, `held`;
//! 2. **Debounce** `0`: [`runs::start_triggered`] at once, keyed `evt:<event>:<key>:<n>` (the
//!    trigger's identity), unless an open or held bucket of the key is waiting: the event joins
//!    it, so an older event never fires after a newer one;
//! 3. **Debounce** `d`: the open bucket of `(workflow, trigger, bucket)` gathers the event (its
//!    newest fields, subject and hold, one more event); a new bucket fires at `first event + d` (a
//!    steady stream still fires), through a `flows.fire` program started with it. A held bucket an
//!    unheld event joins opens, and its program is woken to fire now.
//!
//! A debounce key over 1 KiB refuses its event where the event would be gathered, with a debounce
//! or under a hold that keeps it (`bucket_key_too_long`); at debounce `0` with no hold the key is
//! never stored. A firing that fails in a way that would repeat on every try is recorded as a
//! `refused` run (`trigger_failed`, naming the failure's class) with its delivery, so the inbox
//! moves on. Any other failure is never recorded: the event
//! stays in its workspace's inbox and is tried again there, after a wait that grows to 5 minutes,
//! while every other workspace's events go on.
//!
//! A trigger takes only the events committed once it listened (`listening_since`: the save that
//! made it or changed its kind or filter, its workflow's latest resume), however late a consumer
//! brings one or however long it waits in the inbox (the failure of `e2e-roles` on develop
//! 08fadd3). One committed before that, but once its workflow existed (`created_at`), is recorded
//! `skipped` where the trigger matches it, never run and never dropped silently: `workflow_resumed`
//! when the workflow was resumed since (`resumed_at`), else `trigger_changed`. So a
//! `trigger_changed` row is also recorded for an event the trigger as it was would never have
//! matched: one only its new filter matches, or one a trigger the save added matches, and one
//! delivered again once a save changed its trigger, though the trigger as it was took it (its
//! identity is new). That is noise, never a run (like rows gather into one with a count).
//! During a rolling deploy an older server's resume sets no `resumed_at`, so the events it passes
//! read `trigger_changed`, not `workflow_resumed`: the reason is off, what happens is not. A row
//! such a server writes (`listening_since` NULL) listens since its workflow was created. One
//! committed before its workflow existed starts nothing and records nothing. Every time here is the
//! database's, when its transaction began (an event's is its outbox row's `created_at`), not when
//! it committed: an event whose transaction began before a save or a resume and committed after it
//! counts as before (recorded `skipped`, or nothing at a workflow's first save); one that began
//! after and committed before counts as after, which only the save's own short transaction allows.
//!
//! `flows.fire` waits for its bucket's time, looks at the hold again (`release` waits again,
//! looking at the earlier of the hold's end and 5 minutes; `drop` records the run `skipped`),
//! checks that the trigger is still the one the bucket matched under (else `skipped`,
//! `trigger_changed`), and starts the run through [`runs::start_triggered`], keyed
//! `bkt:<bucket>`. A bucket its program gives up on (31 days) is recorded `skipped` (`gave_up`).
//! Every run a trigger starts goes through it: the chooser checks, the workspace limit and
//! the concurrency rules.

use std::time::Duration;

use async_trait::async_trait;
use ever_one_core::{Event, OneError, WorkspaceId};
use ever_one_flow_api::ValueKind;
use ever_one_flow_api::doc::{self, Document};
use ever_one_flow_api::hold::Hold;
use ever_one_flow_api::placeholder::{self, MapScope};
use ever_one_flow_api::trigger::{Fired, Subject, TriggerKind, TriggerKindSpec, TriggerSource};
use ever_one_plugin_api::EventConsumer;
use ever_one_programs::{
    Flow, Program, ProgramId, Spec, StartOptions, StepCx, StepError, StepResult, WAKE,
};
use ever_one_resources_api::ids::new_id;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Row};
use time::OffsetDateTime;

use crate::Deps;
use crate::run::later;
use crate::runs::{self, Fire};
use crate::store::pg;

/// The consumer's name (its cursor).
pub(crate) const CONSUMER: &str = "flows.triggers";
/// The program that fires a bucket.
pub(crate) const KIND: &str = "flows.fire";
/// A bucket's id prefix.
const BUCKET: &str = "wfb";
/// How often a held bucket looks at its hold again, whether or not the hold has a known end (so a
/// hold released early is seen within it).
const HOLD_LOOK: Duration = Duration::from_mins(5);
/// How long an event's delivery is remembered: a delivery again comes from the consumer's last
/// batch, so a week is far more than enough.
pub(crate) const REMEMBERED: Duration = Duration::from_hours(24 * 7);
/// The longest text a webhook body's field keeps (plan §7.2).
pub(crate) const BODY_TEXT: usize = 1024;
/// The largest a declared field may be, as JSON text: far above a commit, a
/// branch or a list of changed paths, far below what a run row should carry.
pub(crate) const FIELD_BYTES: usize = 32 * 1024;
/// The longest a debounce key may be, in bytes: a key is a
/// name (a branch, a commit's id), and the buckets' index holds at most about 2.7 KB a row.
const BUCKET_KEY_BYTES: usize = 1024;

/// The consumer.
pub(crate) struct TriggerConsumer(pub(crate) Deps);

#[async_trait]
impl EventConsumer for TriggerConsumer {
    fn name(&self) -> &'static str {
        CONSUMER
    }

    fn wants(&self, event_type: &str) -> bool {
        !self.0.triggers.listening(event_type).is_empty()
    }

    /// Only records the event in the inbox of each workspace whose triggers listen to it: that
    /// workspace's `flows.inbox` program takes it ([`take`]).
    async fn handle(&self, event: &Event) -> Result<(), OneError> {
        crate::inbox::record(&self.0, event).await.map(|_| ())
    }
}

/// A trigger row of an active workflow, with what filling its filter needs.
struct TriggerRow {
    workflow: String,
    idx: i32,
    /// Its identity: its key (`trigger_key`, its kind and filter) and its place among its
    /// workflow's triggers of that key ([`identities`]).
    key: String,
    n: i32,
    filter: Value,
    debounce_ms: i64,
    hold_rule: Option<String>,
    document: Value,
    /// Why it did not listen when the event was committed, though its workflow existed
    /// (`trigger_changed`, `workflow_resumed`): an event it matches is recorded `skipped`.
    late: Option<&'static str>,
}

/// What `fields` keeps of a firing: only the fields the kind declares, and of a webhook's `body`
/// only the keys its trigger's `filter.fields` lists, as text of at most 1 KiB. Nothing else of
/// an event or a request is stored or reaches a run. A `null` field reads as absent.
///
/// # Errors
/// `invalid_field: …` naming the first field that is not of its declared type or is over
/// [`FIELD_BYTES`] as JSON text: the event is refused, never run without it.
pub(crate) fn declared(
    spec: &TriggerKindSpec,
    filter: &Map<String, Value>,
    fields: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for field in spec.fields {
        let Some(value) = fields.get(field.name).filter(|v| !v.is_null()) else {
            continue;
        };
        if spec.source == TriggerSource::Webhook && field.name == "body" {
            let allowed: Vec<&str> = filter
                .get("fields")
                .and_then(Value::as_array)
                .map(|keys| keys.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let body: Map<String, Value> = value
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(key, value)| {
                    allowed.contains(&key.as_str())
                        && value.as_str().is_some_and(|text| text.len() <= BODY_TEXT)
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            out.insert(field.name.to_owned(), Value::Object(body));
            continue;
        }
        if !field.kind.accepts(value) {
            let article = match field.kind {
                ValueKind::Object | ValueKind::Array => "an",
                _ => "a",
            };
            return Err(format!(
                "invalid_field: `{}` is not {article} {}, as its kind declares",
                field.name,
                field.kind.as_str()
            ));
        }
        let size = value.to_string().len();
        if size > FIELD_BYTES {
            return Err(format!(
                "invalid_field: `{}` is {size} bytes, over the {FIELD_BYTES} a field may hold",
                field.name
            ));
        }
        out.insert(field.name.to_owned(), value.clone());
    }
    Ok(out)
}

/// Takes one event for `workspace`, from its inbox (the workspace's `flows.inbox` program):
/// for each kind listening to the event's type that names this workspace, the trigger rows that
/// listen, and each whose filter fires; a row that changed or was resumed since the event was
/// committed records it `skipped` ([`trigger_rows`]).
///
/// # Errors
/// A firing's failure that may clear ([`would_repeat`] answers `None`), and storage failures that
/// even recording a failed firing meets: the event stays in the workspace's inbox and is tried
/// again there, which changes nothing it already did (each firing is remembered with its
/// delivery).
pub(crate) async fn take(
    deps: &Deps,
    workspace: WorkspaceId,
    event: &Event,
) -> Result<(), OneError> {
    for kind in deps.triggers.listening(&event.event_type) {
        let Some(matcher) = kind.matcher.clone() else {
            continue;
        };
        if matcher.workspace(event) != Some(workspace) {
            continue;
        }
        let rows = trigger_rows(deps, workspace, kind.spec.id, event).await?;
        if rows.is_empty() {
            continue;
        }
        let name = runs::workspace_name(&deps.pool, workspace).await?;
        for row in rows {
            let Some(filter) = filled(&row, workspace, name.as_deref()) else {
                tracing::warn!(
                    workflow = %row.workflow,
                    trigger = row.idx,
                    "flows: a trigger's filter does not fill; the event is not matched against it"
                );
                continue;
            };
            let Some(fired) = matcher.matches(&filter, event) else {
                continue;
            };
            if let Err(error) = on_fired(deps, &kind, workspace, &row, event, &fired).await {
                let Some(class) = would_repeat(&error) else {
                    return Err(error);
                };
                let from = (event, fired.bucket.as_str());
                failed(deps, &kind, workspace, &row, from, &error, class).await?;
            }
        }
    }
    Ok(())
}

/// The class of a firing's failure when trying again would fail the same way: a database error of
/// SQLSTATE class 22 (data), 23 (constraint) or 54 (size), and the plugin's own refusals (invalid,
/// not found, forbidden). `None` for any other failure, which may clear and goes back to the
/// consumer: a lock or statement timeout, a deadlock or serialization failure, a
/// dropped connection, a pool timeout, a conflict or "too many" from starting or waking the
/// firing's program. Class 42 (syntax or access rule) too: every statement here binds its values,
/// so such an error is a fault of the code or the set-up that every event meets alike (a grant a
/// rollout revoked, a table or a column an old server does not have yet), not of one event;
/// refusing it would lose every event of the incident for good.
fn would_repeat(error: &OneError) -> Option<&'static str> {
    match error {
        OneError::Invalid(_) => Some("invalid"),
        OneError::NotFound(_) => Some("not found"),
        OneError::Forbidden(_) => Some("forbidden"),
        OneError::Upstream { service, message } if service == "postgres" => {
            let (_, code) = message.strip_suffix(')')?.rsplit_once("(SQLSTATE ")?;
            match code.get(..2)? {
                "22" => Some("data"),
                "23" => Some("constraint"),
                "54" => Some("size"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Records a firing whose failure would repeat: a `refused`
/// run of its workflow (`trigger_failed`, naming the failure's `class`, no field kept) and its
/// delivery, in a transaction of its own, so the consumer moves on and such an event never holds
/// back the events after it in its workspace's inbox. The error goes to the server log only (a
/// storage error may quote what the event held). When even this fails (storage down), the event
/// stays in the inbox and is tried again there. `from` is the event and the debounce key
/// it fired under.
async fn failed(
    deps: &Deps,
    kind: &TriggerKind,
    workspace: WorkspaceId,
    row: &TriggerRow,
    (event, bucket): (&Event, &str),
    error: &OneError,
    class: &str,
) -> Result<(), OneError> {
    tracing::warn!(
        workflow = %row.workflow,
        trigger = row.idx,
        event = %event.id,
        %error,
        class,
        "flows: a trigger's firing failed in a way that would repeat; its run is recorded refused (trigger_failed)"
    );
    let now = deps.starter.now();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if remember(&mut tx, row, event, now).await? {
        let fire = Fire {
            workspace,
            workflow: row.workflow.clone(),
            trigger: row.idx,
            kind: kind.spec.id,
            fields: Map::new(),
            dedupe: dedupe(event, row),
            dedupe_by_place: Some(dedupe_by_place(event, row)),
            bucket: bucket.to_owned(),
            skip: None,
            refuse: Some(format!(
                "trigger_failed: the trigger could not take this event, a {class} error that trying again would not change (the server log says more); it is not tried again"
            )),
            now,
        };
        runs::start_triggered(deps, &mut tx, fire).await?;
    }
    tx.commit().await.map_err(pg)
}

/// The trigger rows of `workspace`'s active workflows of `kind` that listen to `event`'s type,
/// of the workflows that existed when it was committed (`created_at` at or before its time). A row
/// that has listened since (`listening_since` at or before the event's time) takes it; any other
/// changed or was resumed after it and is `late`: an event it matches is recorded `skipped`, never
/// run. A row an older server wrote during a rolling deploy (NULL) listens
/// since its workflow was created, as the backfill makes the rows from before the column (it took
/// every event, one committed before its workflow existed too). A consumer whose cursor is still
/// behind an event, one that delivers it again, or an inbox that keeps it waiting may bring it
/// after a workflow was saved: it starts nothing of a workflow saved after it and records
/// nothing.
async fn trigger_rows(
    deps: &Deps,
    workspace: WorkspaceId,
    kind: &str,
    event: &Event,
) -> Result<Vec<TriggerRow>, OneError> {
    let rows = sqlx::query(
        "SELECT t.workflow_id, t.idx, t.trigger_key, t.filter, t.debounce_ms, t.hold_rule,
                v.document,
                COALESCE(t.listening_since, w.created_at) <= $4 AS listens,
                COALESCE(w.resumed_at > $4
                         AND COALESCE(t.listening_since, w.created_at) <= w.resumed_at,
                         false) AS resumed
           FROM p_flows.triggers t
           JOIN p_flows.workflows w ON w.id = t.workflow_id
           JOIN p_flows.versions v ON v.workflow_id = w.id AND v.version = w.current_version
          WHERE t.workspace_id = $1 AND t.kind = $2 AND t.event_types @> ARRAY[$3]::text[]
            AND w.state = 'active' AND w.deleted_at IS NULL
            AND w.created_at <= $4
          ORDER BY t.workflow_id, t.idx",
    )
    .bind(workspace.to_string())
    .bind(kind)
    .bind(event.event_type.as_str())
    .bind(event.ts)
    .fetch_all(&deps.pool)
    .await
    .map_err(pg)?;
    let mut rows = rows
        .iter()
        .map(|r| {
            let late = match (r.try_get("listens")?, r.try_get("resumed")?) {
                (true, _) => None,
                (false, true) => Some("workflow_resumed"),
                (false, false) => Some("trigger_changed"),
            };
            Ok(TriggerRow {
                workflow: r.try_get("workflow_id")?,
                idx: r.try_get("idx")?,
                key: r.try_get("trigger_key")?,
                n: 0,
                filter: r.try_get("filter")?,
                debounce_ms: r.try_get("debounce_ms")?,
                hold_rule: r.try_get("hold_rule")?,
                document: r.try_get("document")?,
                late,
            })
        })
        .collect::<Result<Vec<TriggerRow>, sqlx::Error>>()
        .map_err(pg)?;
    // Every trigger of one key has the kind of the rows asked for and listens to the same types
    // (one save wrote them), so a workflow's rows here hold all of its triggers of each key.
    let places = identities(rows.iter().map(|r| (r.workflow.as_str(), r.key.as_str())));
    for (row, n) in rows.iter_mut().zip(places) {
        row.n = n;
    }
    Ok(rows)
}

/// The place of each trigger among the triggers of the same group (a workflow) and key before it,
/// from 0, for `triggers` in order: with its key, a trigger's identity. A save keeps a trigger's
/// listening time by it (`save.rs`, `kept`), and its deliveries and its runs' keys are remembered
/// by it, so a save that moves a trigger, or swaps two, keeps all three, and two triggers of the
/// same kind and filter in one workflow still fire once each.
pub(crate) fn identities<'a>(triggers: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<i32> {
    let mut seen: std::collections::HashMap<(&str, &str), i32> = std::collections::HashMap::new();
    triggers
        .into_iter()
        .map(|group_key| {
            let n = seen.entry(group_key).or_insert(0);
            *n += 1;
            *n - 1
        })
        .collect()
}

/// The key of the run `event` starts through trigger `row`: one per event and trigger identity.
fn dedupe(event: &Event, row: &TriggerRow) -> String {
    format!("evt:{}:{}:{}", event.id, row.key, row.n)
}

/// The key the run `event` started through the trigger at `row`'s place had before triggers were
/// remembered by identity, which runs started before the deploy, and by an older server during
/// it, keep.
fn dedupe_by_place(event: &Event, row: &TriggerRow) -> String {
    format!("evt:{}:{}", event.id, row.idx)
}

/// A row's filter with its placeholders filled (the workflow's input defaults, the workspace);
/// `None` when one does not fill.
fn filled(row: &TriggerRow, workspace: WorkspaceId, name: Option<&str>) -> Option<Value> {
    if !row.filter.to_string().contains("{{") {
        return Some(row.filter.clone());
    }
    let document: Document = doc::from_value(&row.document).ok()?;
    let mut scope = MapScope {
        inputs: runs::check_inputs(&document, &json!({}))
            .ok()?
            .as_object()
            .cloned()
            .unwrap_or_default(),
        ..MapScope::default()
    };
    scope
        .workspace
        .insert("id".into(), json!(workspace.to_string()));
    if let Some(name) = name {
        scope.workspace.insert("name".into(), json!(name));
    }
    placeholder::resolve(&row.filter, &scope).ok()
}

/// Remembers that `event` reached trigger `row`, by its identity, forgetting old deliveries;
/// `false` when it had already, wherever a save moved the trigger since. For one release it is
/// remembered by place too (`p_flows.deliveries`), as an older server remembers it and looks for
/// it, which this code never reads: during the rolling deploy an older server taking the event
/// again finds it and starts nothing, unless a save moved the trigger since. It goes once no older
/// server can run.
async fn remember(
    tx: &mut PgConnection,
    row: &TriggerRow,
    event: &Event,
    now: OffsetDateTime,
) -> Result<bool, OneError> {
    let first = sqlx::query(
        "INSERT INTO p_flows.trigger_deliveries (workflow_id, trigger_key, trigger_n, event_id, at)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
    )
    .bind(&row.workflow)
    .bind(&row.key)
    .bind(row.n)
    .bind(event.id.to_string())
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected()
        == 1;
    if first {
        sqlx::query(
            "INSERT INTO p_flows.deliveries (workflow_id, trigger_idx, event_id, at)
             VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
        )
        .bind(&row.workflow)
        .bind(row.idx)
        .bind(event.id.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
        forget_old(tx, now).await?;
    }
    Ok(first)
}

/// What one firing of one trigger row does, in one transaction: once per event and trigger.
async fn on_fired(
    deps: &Deps,
    kind: &TriggerKind,
    workspace: WorkspaceId,
    row: &TriggerRow,
    event: &Event,
    fired: &Fired,
) -> Result<(), OneError> {
    let now = deps.starter.now();
    let filter = row.filter.as_object().cloned().unwrap_or_default();
    let (fields, invalid) = match declared(&kind.spec, &filter, &fired.fields) {
        Ok(fields) => (fields, None),
        Err(why) => (Map::new(), Some(why)),
    };
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !remember(&mut tx, row, event, now).await? {
        // Delivered before: whatever it did then stands.
        return Ok(());
    }
    let hold = match (&fired.subject, kind.spec.holdable, &invalid, row.late) {
        (Some(subject), true, None, None) => deps.holds.held(workspace, subject, now).await,
        _ => None,
    };
    let debounce = Duration::from_millis(u64::try_from(row.debounce_ms).unwrap_or(0));
    // A key is stored, and indexed, only where its event is gathered: under a hold that keeps it,
    // or with a debounce (an event at debounce 0 joins a bucket of its key only when one waits,
    // which a key this long never has). There, one over the bound is refused at once, never tried
    // against the buckets' index.
    let gathers = row.late.is_none()
        && match &hold {
            Some(_) => row.hold_rule.as_deref() != Some("drop"),
            None => !debounce.is_zero(),
        };
    let (fields, refuse) = match invalid {
        None if gathers && fired.bucket.len() > BUCKET_KEY_BYTES => (
            Map::new(),
            Some(format!(
                "bucket_key_too_long: the event's debounce key is {} bytes, over the {BUCKET_KEY_BYTES} a key may be",
                fired.bucket.len()
            )),
        ),
        refuse => (fields, refuse),
    };
    let fire = Fire {
        workspace,
        workflow: row.workflow.clone(),
        trigger: row.idx,
        kind: kind.spec.id,
        fields,
        dedupe: dedupe(event, row),
        dedupe_by_place: Some(dedupe_by_place(event, row)),
        bucket: fired.bucket.clone(),
        skip: None,
        refuse,
        now,
    };
    let gathered = |held: Option<&Hold>| Gathered {
        fire_at: later(now, debounce),
        held: held.is_some(),
        held_until: held.and_then(|h| h.until),
        filter: row.filter.clone(),
    };
    let id = event.id.to_string();
    match hold {
        // Committed before the trigger listened as it is now, though its workflow existed: it
        // changed, or the workflow was resumed, since. Never run, never
        // dropped silently, and never refused: what it holds is never judged, since it would not
        // have started a run whatever its fields or its key.
        _ if row.late.is_some() => {
            let fire = Fire {
                skip: row.late,
                refuse: None,
                ..fire
            };
            let outcome = runs::start_triggered(deps, &mut tx, fire).await?;
            tracing::debug!(
                ?outcome,
                "flows: an event committed before its trigger listened as it is now was recorded skipped"
            );
        }
        _ if fire.refuse.is_some() => {
            let outcome = runs::start_triggered(deps, &mut tx, fire).await?;
            tracing::debug!(
                ?outcome,
                "flows: an event was refused (its fields or its key)"
            );
        }
        Some(_) if row.hold_rule.as_deref() == Some("drop") => {
            let fire = Fire {
                skip: Some("held"),
                ..fire
            };
            let outcome = runs::start_triggered(deps, &mut tx, fire).await?;
            tracing::debug!(?outcome, "flows: a held subject's event was dropped");
        }
        Some(hold) => {
            gather(deps, &mut tx, &fire, row, fired, &id, gathered(Some(&hold))).await?;
        }
        // An event no hold keeps joins a bucket of its key that is still waiting: run at once, it
        // would act before the older event the bucket holds.
        None if debounce.is_zero() && !waiting(&mut tx, row, &fired.bucket).await? => {
            let outcome = runs::start_triggered(deps, &mut tx, fire).await?;
            tracing::debug!(?outcome, "flows: a trigger fired");
        }
        None => {
            gather(deps, &mut tx, &fire, row, fired, &id, gathered(None)).await?;
        }
    }
    tx.commit().await.map_err(pg)
}

/// Whether trigger `row` has an open or held bucket of `key`.
async fn waiting(tx: &mut PgConnection, row: &TriggerRow, key: &str) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_flows.buckets WHERE workflow_id = $1 AND trigger_idx = $2
                           AND bucket_key = $3 AND state IN ('open', 'held'))",
    )
    .bind(&row.workflow)
    .bind(row.idx)
    .bind(key)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)
}

/// Forgets deliveries older than [`REMEMBERED`], a few at a time, by identity and by place (written
/// for an older server only, `remember`).
async fn forget_old(tx: &mut PgConnection, now: OffsetDateTime) -> Result<(), OneError> {
    let before = now - REMEMBERED;
    for statement in [
        "DELETE FROM p_flows.trigger_deliveries WHERE ctid IN
           (SELECT ctid FROM p_flows.trigger_deliveries WHERE at < $1 LIMIT 100)",
        "DELETE FROM p_flows.deliveries WHERE ctid IN
           (SELECT ctid FROM p_flows.deliveries WHERE at < $1 LIMIT 100)",
    ] {
        sqlx::query(statement)
            .bind(before)
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
    }
    Ok(())
}

/// When a bucket fires, whether a hold keeps it (until when, when that is known), and the filter
/// its event matched under.
struct Gathered {
    fire_at: OffsetDateTime,
    held: bool,
    held_until: Option<OffsetDateTime>,
    filter: Value,
}

/// Gathers an event into its open (or held) bucket, which takes the event's fields, subject, hold
/// and the trigger it matched under; a new bucket starts the `flows.fire` that fires it, and a
/// held one the event releases is woken to fire now, in the same transaction.
async fn gather(
    deps: &Deps,
    tx: &mut PgConnection,
    fire: &Fire,
    row: &TriggerRow,
    fired: &Fired,
    event: &str,
    gathered: Gathered,
) -> Result<(), OneError> {
    let id = new_id(BUCKET);
    let state = if gathered.held { "held" } else { "open" };
    let subject = fired
        .subject
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| OneError::Internal(format!("a subject: {e}")))?;
    // The bucket the event joins, as it was: one held that this event releases is woken below.
    let was: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT state, program_id FROM p_flows.buckets
          WHERE workflow_id = $1 AND trigger_idx = $2 AND bucket_key = $3
            AND state IN ('open', 'held')
          FOR UPDATE",
    )
    .bind(&row.workflow)
    .bind(row.idx)
    .bind(&fired.bucket)
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?;
    let (bucket, inserted): (String, bool) = sqlx::query_as(
        "INSERT INTO p_flows.buckets (id, workflow_id, trigger_idx, bucket_key, first_at, fire_at,
                                      held_until, last_event, fields, events, state, subject,
                                      trigger_kind, trigger_filter)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 1, $10, $11, $12, $13)
         ON CONFLICT (workflow_id, trigger_idx, bucket_key) WHERE state IN ('open', 'held')
         DO UPDATE SET fields = EXCLUDED.fields, events = p_flows.buckets.events + 1,
                       last_event = EXCLUDED.last_event, subject = EXCLUDED.subject,
                       held_until = EXCLUDED.held_until, state = EXCLUDED.state,
                       trigger_kind = EXCLUDED.trigger_kind,
                       trigger_filter = EXCLUDED.trigger_filter
         RETURNING id, (xmax = 0)",
    )
    .bind(&id)
    .bind(&row.workflow)
    .bind(row.idx)
    .bind(&fired.bucket)
    .bind(fire.now)
    .bind(gathered.fire_at)
    .bind(gathered.held_until)
    .bind(event)
    .bind(Value::Object(fire.fields.clone()))
    .bind(state)
    .bind(subject)
    .bind(fire.kind)
    .bind(&gathered.filter)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    if inserted {
        let started = deps
            .starter
            .start::<FireProgram>(
                &mut *tx,
                Some(&bucket),
                &FireState {
                    bucket: bucket.clone(),
                },
                StartOptions {
                    workspace: Some(fire.workspace),
                    created_by: None,
                    on_conflict: None,
                },
            )
            .await?;
        sqlx::query("UPDATE p_flows.buckets SET program_id = $2 WHERE id = $1")
            .bind(&bucket)
            .bind(started.id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(pg)?;
    } else if !gathered.held
        && let Some((was, Some(program))) = was
        && was == "held"
        && let Ok(program) = ProgramId::parse(&program)
    {
        // Released by this event: its program looks now, not at the hold's end.
        deps.starter.signal(&mut *tx, &program, WAKE).await?;
    }
    Ok(())
}

/// What `flows.fire` remembers: its bucket.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct FireState {
    pub(crate) bucket: String,
}

/// The program that fires a bucket.
#[derive(Clone)]
pub(crate) struct FireProgram(pub(crate) Deps);

#[async_trait]
impl Program for FireProgram {
    const KIND: &'static str = KIND;
    type State = FireState;

    fn spec(&self) -> Spec {
        Spec {
            on_fail: Some("gave_up"),
            hard_deadline: Some(Duration::from_hours(24 * 31)),
            ..Spec::DEFAULT
        }
    }

    async fn step(&self, cx: &mut StepCx<'_>, state: &mut FireState) -> StepResult {
        match cx.label() {
            // The engine gave up (out of time or tries): the bucket is recorded and goes, so its
            // key opens again.
            "gave_up" => self.give_up(cx, state).await,
            _ => self.fire(cx, state).await,
        }
    }
}

/// A bucket as `flows.fire` reads it, locked.
struct Bucket {
    workflow: String,
    idx: i32,
    /// Its debounce key.
    key: String,
    fire_at: OffsetDateTime,
    fields: Value,
    state: String,
    subject: Option<Value>,
    /// The trigger kind and filter its newest event matched under (`None` for a bucket from
    /// before they were kept).
    kind: Option<String>,
    filter: Option<Value>,
}

/// Locks bucket `id` in the caller's transaction.
async fn lock_bucket(conn: &mut PgConnection, id: &str) -> Result<Option<Bucket>, OneError> {
    let row = sqlx::query(
        "SELECT workflow_id, trigger_idx, bucket_key, fire_at, fields, state, subject,
                trigger_kind, trigger_filter
           FROM p_flows.buckets WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    row.map(|r| {
        Ok(Bucket {
            workflow: r.try_get("workflow_id")?,
            idx: r.try_get("trigger_idx")?,
            key: r.try_get("bucket_key")?,
            fire_at: r.try_get("fire_at")?,
            fields: r.try_get("fields")?,
            state: r.try_get("state")?,
            subject: r.try_get("subject")?,
            kind: r.try_get("trigger_kind")?,
            filter: r.try_get("trigger_filter")?,
        })
    })
    .transpose()
    .map_err(pg)
}

/// Ends bucket `id` (`fired`, `dropped`).
async fn settle(conn: &mut PgConnection, id: &str, state: &str) -> Result<(), OneError> {
    sqlx::query("UPDATE p_flows.buckets SET state = $2 WHERE id = $1")
        .bind(id)
        .bind(state)
        .execute(&mut *conn)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// A storage failure tried again; anything else ends the program (`gave_up`).
fn step_error(e: OneError) -> StepError {
    match e {
        OneError::Upstream { .. } | OneError::Conflict(_) | OneError::TooMany(_) => {
            StepError::transient(e)
        }
        other => StepError::permanent(other),
    }
}

/// The trigger at a bucket's index as it is now.
struct TriggerNow {
    kind: String,
    filter: Value,
    hold: Option<String>,
}

/// A bucket's workflow's workspace and the trigger at the bucket's index as it is now (`None` when
/// the workflow no longer has one there); `None` when the workflow is gone or paused.
async fn trigger_of(
    conn: &mut PgConnection,
    workflow: &str,
    idx: i32,
) -> Result<Option<(WorkspaceId, Option<TriggerNow>)>, OneError> {
    type Found = (String, Option<String>, Option<Value>, Option<String>);
    let row: Option<Found> = sqlx::query_as(
        "SELECT w.workspace_id, t.kind, t.filter, t.hold_rule
           FROM p_flows.workflows w
           LEFT JOIN p_flows.triggers t ON t.workflow_id = w.id AND t.idx = $2
          WHERE w.id = $1 AND w.state = 'active' AND w.deleted_at IS NULL",
    )
    .bind(workflow)
    .bind(idx)
    .fetch_optional(&mut *conn)
    .await
    .map_err(pg)?;
    let Some((workspace, kind, filter, hold)) = row else {
        return Ok(None);
    };
    let workspace = workspace
        .parse()
        .map_err(|_| OneError::Internal("a workflow's workspace id".into()))?;
    let now = kind.map(|kind| TriggerNow {
        kind,
        filter: filter.unwrap_or(Value::Null),
        hold,
    });
    Ok(Some((workspace, now)))
}

impl FireProgram {
    /// Waits for the bucket's time, looks at its hold again, checks its trigger, then starts its
    /// run.
    async fn fire(&self, cx: &mut StepCx<'_>, state: &FireState) -> StepResult {
        let deps = &self.0;
        let now = cx.now();
        let conn = cx.tx().await?;
        let Some(bucket) = lock_bucket(conn, &state.bucket)
            .await
            .map_err(StepError::transient)?
        else {
            return Flow::done(&json!({ "fired": false }));
        };
        if !matches!(bucket.state.as_str(), "open" | "held") {
            return Flow::done(&json!({ "fired": false }));
        }
        if now < bucket.fire_at {
            return Ok(Flow::until(bucket.fire_at));
        }
        let Some((workspace, trigger)) = trigger_of(conn, &bucket.workflow, bucket.idx)
            .await
            .map_err(StepError::transient)?
        else {
            // Its workflow is gone or paused: nothing fires.
            settle(conn, &state.bucket, "dropped")
                .await
                .map_err(StepError::transient)?;
            return Flow::done(&json!({ "fired": false }));
        };
        let changed = !bucket.matched_under(trigger.as_ref());
        let Some(kind) = bucket.kind_of(deps, trigger.as_ref()) else {
            // A kind no plugin registers any more: nothing can be recorded under it.
            settle(conn, &state.bucket, "dropped")
                .await
                .map_err(StepError::transient)?;
            return Flow::done(&json!({ "fired": false }));
        };
        let fire = bucket.fire(state, workspace, &kind, now);
        if changed {
            return record(
                deps,
                conn,
                &state.bucket,
                Fire {
                    skip: Some("trigger_changed"),
                    ..fire
                },
            )
            .await;
        }
        let hold_rule = trigger.and_then(|t| t.hold);
        let subject: Option<Subject> = bucket.subject.and_then(|s| serde_json::from_value(s).ok());
        let held = match (&subject, kind.spec.holdable) {
            (Some(subject), true) => deps.holds.held(workspace, subject, now).await,
            _ => None,
        };
        if let Some(hold) = held {
            if hold_rule.as_deref() == Some("drop") {
                return record(
                    deps,
                    conn,
                    &state.bucket,
                    Fire {
                        skip: Some("held"),
                        ..fire
                    },
                )
                .await;
            }
            sqlx::query("UPDATE p_flows.buckets SET state = 'held', held_until = $2 WHERE id = $1")
                .bind(&state.bucket)
                .bind(hold.until)
                .execute(&mut *conn)
                .await
                .map_err(|e| StepError::transient(pg(e)))?;
            // At the hold's end or the next look, whichever comes first: a
            // hold released early is seen within the look.
            let look = later(now, HOLD_LOOK);
            let until = hold.until.map_or(look, |until| until.min(look));
            return Ok(Flow::until(until.max(later(now, Duration::from_secs(1)))));
        }
        let outcome = runs::start_triggered(deps, conn, fire)
            .await
            .map_err(step_error)?;
        settle(conn, &state.bucket, "fired")
            .await
            .map_err(StepError::transient)?;
        Flow::done(&json!({ "fired": true, "outcome": outcome.name() }))
    }

    /// The engine gave up on the bucket (its 31 days, or its tries): its run is recorded `skipped`
    /// (`gave_up`) with the bucket's fields, never dropped silently.
    async fn give_up(&self, cx: &mut StepCx<'_>, state: &FireState) -> StepResult {
        let deps = &self.0;
        let now = cx.now();
        let conn = cx.tx().await?;
        let Some(bucket) = lock_bucket(conn, &state.bucket)
            .await
            .map_err(StepError::transient)?
        else {
            return Flow::done(&json!({ "fired": false }));
        };
        if !matches!(bucket.state.as_str(), "open" | "held") {
            return Flow::done(&json!({ "fired": false }));
        }
        let found = trigger_of(conn, &bucket.workflow, bucket.idx)
            .await
            .map_err(StepError::transient)?;
        let kind = bucket.kind_of(deps, found.as_ref().and_then(|(_, t)| t.as_ref()));
        let (Some((workspace, _)), Some(kind)) = (found, kind) else {
            settle(conn, &state.bucket, "dropped")
                .await
                .map_err(StepError::transient)?;
            return Flow::done(&json!({ "fired": false }));
        };
        let fire = Fire {
            skip: Some("gave_up"),
            ..bucket.fire(state, workspace, &kind, now)
        };
        record(deps, conn, &state.bucket, fire).await
    }
}

impl Bucket {
    /// Whether the trigger at the bucket's index is still the one its newest event matched under: a
    /// bucket keeps the declared fields, not its event, so it cannot be matched again. A bucket
    /// from before the trigger was kept matches any trigger there.
    fn matched_under(&self, trigger: Option<&TriggerNow>) -> bool {
        match (trigger, &self.kind, &self.filter) {
            (None, _, _) => false,
            (Some(now), Some(kind), Some(filter)) => now.kind == *kind && now.filter == *filter,
            (Some(_), _, _) => true,
        }
    }

    /// The trigger kind the bucket's run is recorded under: the one it matched under, else the
    /// trigger's at its index now; `None` when no plugin registers it.
    fn kind_of(&self, deps: &Deps, trigger: Option<&TriggerNow>) -> Option<TriggerKind> {
        self.kind
            .as_deref()
            .or(trigger.map(|t| t.kind.as_str()))
            .and_then(|kind| deps.triggers.get(kind))
    }

    /// The start the bucket asks for, keyed `bkt:<bucket>`.
    fn fire(
        &self,
        state: &FireState,
        workspace: WorkspaceId,
        kind: &TriggerKind,
        now: OffsetDateTime,
    ) -> Fire {
        Fire {
            workspace,
            workflow: self.workflow.clone(),
            trigger: self.idx,
            kind: kind.spec.id,
            fields: self.fields.as_object().cloned().unwrap_or_default(),
            dedupe: format!("bkt:{}", state.bucket),
            dedupe_by_place: None,
            bucket: self.key.clone(),
            skip: None,
            refuse: None,
            now,
        }
    }
}

/// Records the run of a bucket that does not fire (`fire.skip`) and drops the bucket.
async fn record(deps: &Deps, conn: &mut PgConnection, bucket: &str, fire: Fire) -> StepResult {
    let outcome = runs::start_triggered(deps, conn, fire)
        .await
        .map_err(step_error)?;
    settle(conn, bucket, "dropped")
        .await
        .map_err(StepError::transient)?;
    Flow::done(&json!({ "fired": false, "outcome": outcome.name() }))
}

#[cfg(test)]
mod tests {
    use ever_one_flow_api::trigger::{TriggerKindSpec, TriggerSource};
    use ever_one_flow_api::{Output, ValueKind};
    use serde_json::json;

    const FIELDS: &[Output] = &[
        Output {
            name: "app",
            kind: ValueKind::String,
            description: "The app.",
        },
        Output {
            name: "count",
            kind: ValueKind::Number,
            description: "A count.",
        },
    ];

    /// Only what a kind declares reaches a run: an event's other data is left out, and a
    /// webhook's body keeps only the keys its filter lists, as short text.
    #[test]
    fn a_firing_keeps_only_declared_fields() {
        let event = TriggerKindSpec {
            fields: FIELDS,
            source: TriggerSource::Event { types: &["x"] },
            ..TriggerKindSpec::new("x", "test", "X")
        };
        let given = json!({ "app": "res_a", "count": null, "token": "not-declared" });
        let kept =
            super::declared(&event, &serde_json::Map::new(), given.as_object().unwrap()).unwrap();
        assert_eq!(serde_json::Value::Object(kept), json!({ "app": "res_a" }));
        let filter = json!({ "fields": ["app"] });
        let long = "x".repeat(super::BODY_TEXT + 1);
        let given = json!({
            "body": { "app": "res_a", "other": "secret-ish", "long": long, "deep": { "a": 1 } },
            "delivery": "d1", "headers": { "authorization": "nope" }
        });
        let kept = super::declared(
            &crate::kinds::WEBHOOK,
            filter.as_object().unwrap(),
            given.as_object().unwrap(),
        )
        .unwrap();
        assert_eq!(
            serde_json::Value::Object(kept),
            json!({ "body": { "app": "res_a" }, "delivery": "d1" })
        );
        // Control: a listed key over the length is left out too, and none listed keeps none.
        let filter = json!({ "fields": ["long"] });
        let kept = super::declared(
            &crate::kinds::WEBHOOK,
            filter.as_object().unwrap(),
            given.as_object().unwrap(),
        )
        .unwrap();
        assert_eq!(kept["body"], json!({}));
    }

    /// Which failures refuse a firing at once. A database
    /// error of class 22, 23 or 54 and the plugin's own refusals would repeat; a timeout, a
    /// deadlock, a serialization failure, a dropped connection, a pool timeout (no SQLSTATE), a
    /// conflict, "too many" and another service's error may clear. So
    /// may class 42, a fault of the code or the set-up that every event meets alike (a grant a
    /// rollout revoked, a table or a column an old server does not have yet).
    #[test]
    fn only_a_failure_that_would_repeat_refuses_a_firing() {
        use ever_one_core::OneError;
        let pg = |code: &str| OneError::Upstream {
            service: "postgres".into(),
            message: format!("database: error returned from database: boom (SQLSTATE {code})"),
        };
        for (code, class) in [
            ("22001", "data"),
            ("23505", "constraint"),
            ("54000", "size"),
        ] {
            assert_eq!(super::would_repeat(&pg(code)), Some(class), "{code}");
        }
        for code in [
            "40001", "40P01", "55P03", "57014", "08006", "53300", "42601", "42501", "42P01",
            "42703",
        ] {
            assert_eq!(super::would_repeat(&pg(code)), None, "{code}");
        }
        assert_eq!(
            super::would_repeat(&OneError::invalid("x")),
            Some("invalid")
        );
        assert_eq!(
            super::would_repeat(&OneError::not_found("x")),
            Some("not found")
        );
        assert_eq!(
            super::would_repeat(&OneError::Forbidden("x".into())),
            Some("forbidden")
        );
        for may_clear in [
            OneError::Upstream {
                service: "postgres".into(),
                message: "database: pool timed out while waiting for an open connection".into(),
            },
            OneError::Upstream {
                service: "work".into(),
                message: "boom (SQLSTATE 23505)".into(),
            },
            OneError::conflict("x"),
            OneError::too_many("x"),
            OneError::Internal("x".into()),
        ] {
            assert_eq!(super::would_repeat(&may_clear), None, "{may_clear}");
        }
    }

    /// A declared field of another type than declared, or over 32 KiB,
    /// refuses the firing, naming the field.
    #[test]
    fn a_field_not_as_declared_refuses_the_firing() {
        let event = TriggerKindSpec {
            fields: FIELDS,
            source: TriggerSource::Event { types: &["x"] },
            ..TriggerKindSpec::new("x", "test", "X")
        };
        let none = serde_json::Map::new();
        let wrong = json!({ "app": "res_a", "count": "nine" });
        let why = super::declared(&event, &none, wrong.as_object().unwrap()).unwrap_err();
        assert!(
            why.starts_with("invalid_field: `count` is not a number"),
            "{why}"
        );
        let big = json!({ "app": "a".repeat(super::FIELD_BYTES) });
        let why = super::declared(&event, &none, big.as_object().unwrap()).unwrap_err();
        assert!(why.contains("`app`") && why.contains("32768"), "{why}");
        // Control: at the size, of its type.
        let fits = json!({ "app": "a".repeat(super::FIELD_BYTES - 2), "count": 9 });
        assert!(super::declared(&event, &none, fits.as_object().unwrap()).is_ok());
    }
}
