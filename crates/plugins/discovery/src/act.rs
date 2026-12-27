//! Operating an adopted thing where it runs (spec 080 decision 23): `discovery.inspect`
//! (`status`, `logs`) and `discovery.act` (the verbs that change what runs), and the alias map
//! each place is handed.
//!
//! A place acts only on the objects of the last alias map it was given: every active adoption
//! there whose item is present and answers to a verb, as `{ resource, kind, native }`
//! ([`aliases`]). `resource` is the id of the `adopted` resource the adoption made (`res_…`),
//! or the adoption's id (`adp_…`) for an adoption that has none (made by an older version, or in a
//! build without the resource model): the place takes either, since it only matches the names it
//! was handed, and each map replaces the last whole; `kind` is the item's kind; `native` is the
//! item's key without its `<kind>:` prefix (a container's, a stack's or a unit's own name). An
//! adoption whose item went, or whose name is not exactly a key, is left out.
//!
//! **A place's answer to its map**: a place drops each entry it will not act on, says why, and
//! keeps the rest in force; it also says what it carries out in place now. Both are kept
//! ([`answered`]): each dropped adoption's reason (`place_refused`, shown on the adoption), and the
//! offer (`p_discovery.place_offers`); a change is announced as `discovery.place_answered` with an
//! audit row of the platform's own. An older place that refuses a map whole still refuses every
//! verb with its reasons.
//!
//! One verb on one adopted item:
//!
//! 1. the adoption must be active and the workspace's (404 otherwise, whatever the verb);
//! 2. `discovery.inspect` (`status`, `logs`) needs `discovery:read`; `discovery.act` (`start`,
//!    `stop`, `restart`, `reload`) needs `discovery:operate`, so no surface offers a change
//!    behind a read permission;
//! 3. the verb must be one the adoption recorded at adoption time (422 `verb_unavailable`);
//! 4. under the place's lock (one "read the map, hand it over, act" at a time per place, so an
//!    older map never lands after a newer one), the adoption is read again, an `asked` audit row
//!    is written, the place is handed its whole map (the acting adoption first, so the size cap
//!    never leaves it out), then asked for the verb, with who asked, the plan and the act's
//!    idempotency key; no transaction is open across either call. A place that dropped this
//!    adoption from its map (or refused the map whole) is not asked for the verb: 422
//!    `aliases_refused` with the place's reasons for this adoption. At a place whose source takes
//!    its verbs from the place, a verb the place does not offer now is not asked for either: 501
//!    `source_unsupported`, with what would allow it (and a place that cannot take a map now
//!    offers nothing). A place of another source that cannot take a map now is still asked, so
//!    its answer says what is missing for this verb;
//! 5. an `answered` audit row records the outcome (never what the place answered: a log's lines
//!    are the person's, not the audit's), and a verb that changes what runs publishes
//!    `discovery.acted`. Steps 4 and 5 run in a task of their own: a caller that goes away does
//!    not cut a verb off between its two rows;
//! 6. the answer is the place's own (`{ "state" … }`, `{ "lines" … }`). A changing verb sent and
//!    not confirmed in time is 504 `act_unconfirmed`, never "offline, try again": it may have
//!    run. The caller may name the act (`request`, or the `Idempotency-Key` header): the same
//!    name is the same act, which the place answers from its record instead of running it again.
//!
//! **The plan** a place needs for a changing verb and for a new alias map is, for now, the
//! adoption's id: it names what the person confirmed when they adopted the item. When plans are
//! signed into the node's session (spec 025 / H04) this becomes the signed plan's id.
//!
//! After `discovery.adopt` and `discovery.release` the map of each place they touched is sent
//! again, best effort and in the background ([`resync_later`]): a place that is offline then is
//! handed it before the next act anyway.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use ever_one_core::{Authorizer as _, OneError, Principal, WorkspaceId};
use ever_one_discovery_api::adopt::MAX_ALIASES;
use ever_one_discovery_api::{
    Action, Alias, AliasMap, DiscoverySource, InPlaceOffer, SourceError, Synced, Verb,
};
use ever_one_plugin_api::ActionContext;
use serde_json::{Value, json};
use sqlx::Row;

use crate::errors::{self, Reason};
use crate::store::{self, pg};
use crate::{Deps, ids};

/// The permission a verb that changes what runs needs.
pub(crate) const OPERATE: &str = "discovery:operate";

/// How long handing a place its alias map may take before an act.
const SYNC_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a verb may take at the place.
const ACT_TIMEOUT: Duration = Duration::from_mins(2);

/// How long the best-effort map after an adoption or a release may take.
const RESYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// How many places a background map hand-over reaches at once.
const RESYNC_AT_ONCE: usize = 4;

/// The longest act name (`request`) a caller may give.
pub(crate) const MAX_REQUEST: usize = 64;

/// One lock per place, in this process: a place's link lives on one replica, so this orders
/// every map hand-over and act at it.
#[derive(Clone, Default)]
pub(crate) struct PlaceLocks(Arc<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>);

impl PlaceLocks {
    /// The lock of the place `kind:id` of `workspace`.
    pub(crate) fn of(
        &self,
        workspace: WorkspaceId,
        kind: &str,
        id: &str,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let name = format!("{workspace}:{kind}:{id}");
        if let Some(lock) = all.get(&name).and_then(Weak::upgrade) {
            return lock;
        }
        // Forget the places nobody holds any more, so the table stays small.
        all.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        all.insert(name, Arc::downgrade(&lock));
        lock
    }
}

/// The alias entry of an adoption, or `None` when its name cannot be one the place will take:
/// longer than an alias field, with a character an alias cannot hold, or not exactly an
/// inventory key (the place matches every alias to one item it found, by key).
fn entry(resource: String, kind: String, key: &str) -> Option<Alias> {
    let alias = Alias {
        native: native(&kind, key).to_owned(),
        resource,
        kind,
    };
    let fits = AliasMap::new(vec![alias.clone()]).is_ok();
    let exact = alias.key().is_some_and(|exact| exact == key);
    (fits && exact).then_some(alias)
}

/// The alias map of the place `source_kind:source_id` of `workspace`: every active adoption
/// there whose item is present and answers to a verb, `acting` first, then oldest first, at most
/// [`MAX_ALIASES`]. An adoption whose name cannot be an alias ([`entry`]) is left out and logged:
/// the place will not act on it, which is the safe answer.
///
/// # Errors
/// Storage failures.
pub(crate) async fn aliases(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    source_kind: &str,
    source_id: &str,
    acting: Option<&str>,
) -> Result<AliasMap, OneError> {
    let rows = sqlx::query(
        "SELECT coalesce(a.resource, a.id) AS resource, i.kind, a.item_key
           FROM p_discovery.adoptions a
           JOIN p_discovery.items i ON i.id = a.item_id
          WHERE a.workspace_id = $1 AND a.source_kind = $2 AND a.source_id = $3
            AND a.released_at IS NULL AND i.gone_at IS NULL AND cardinality(a.verbs) > 0
          ORDER BY coalesce(a.id = $4, false) DESC, a.adopted_at, a.id
          LIMIT $5",
    )
    .bind(workspace.to_string())
    .bind(source_kind)
    .bind(source_id)
    .bind(acting)
    .bind(i64::try_from(MAX_ALIASES).unwrap_or(2_000))
    .fetch_all(pool)
    .await
    .map_err(pg)?;
    let mut entries = Vec::with_capacity(rows.len());
    for r in &rows {
        let resource: String = r.try_get("resource").map_err(pg)?;
        let kind: String = r.try_get("kind").map_err(pg)?;
        let key: String = r.try_get("item_key").map_err(pg)?;
        match entry(resource.clone(), kind, &key) {
            Some(alias) => entries.push(alias),
            None => {
                tracing::warn!(%resource, "discovery: an adoption's name cannot be an alias; its place will not act on it");
            }
        }
    }
    AliasMap::new(entries).map_err(|e| OneError::internal(e.to_string()))
}

/// The object's own name at its place: the item key without its `<kind>:` prefix.
fn native<'a>(kind: &str, key: &'a str) -> &'a str {
    key.strip_prefix(kind)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(key)
}

/// Who a principal is for a place's audit line (an account id, or `system`).
fn who(principal: &Principal) -> String {
    principal
        .account()
        .map_or_else(|| "system".to_owned(), |a| a.to_string())
}

/// Which surface a principal came through, when it says: a browser session is the console, a key
/// is the API (the CLI, CI and MCP clients use keys), the assistant is itself.
fn surface(principal: &Principal) -> &'static str {
    match principal {
        Principal::Account { .. } | Principal::WorkspaceSession { .. } => "console",
        Principal::ApiKey { .. } => "api_key",
        Principal::Assistant { .. } => "assistant",
        Principal::System => "platform",
        _ => "unknown",
    }
}

/// Hands each of `places` (`(source kind, place id, plan)`) its alias map again, in the
/// background and best effort ([`resync`]).
pub(crate) fn resync_later(
    deps: &Deps,
    workspace: WorkspaceId,
    places: Vec<(String, String, String)>,
    principal: Option<String>,
) {
    let deps = deps.clone();
    tokio::spawn(async move { resync(&deps, workspace, &places, principal.as_deref()).await });
}

/// Hands each of `places` its alias map again, a few at a time, each under its place's lock:
/// an error or a place that does not answer in time is logged, never returned.
pub(crate) async fn resync(
    deps: &Deps,
    workspace: WorkspaceId,
    places: &[(String, String, String)],
    principal: Option<&str>,
) {
    let mut done = BTreeSet::new();
    let gate = Arc::new(tokio::sync::Semaphore::new(RESYNC_AT_ONCE));
    let mut running = tokio::task::JoinSet::new();
    for (kind, id, plan) in places {
        if !done.insert((kind.clone(), id.clone())) {
            continue;
        }
        let (deps, gate) = (deps.clone(), gate.clone());
        let (kind, id, plan) = (kind.clone(), id.clone(), plan.clone());
        let principal = principal.map(str::to_owned);
        running.spawn(async move {
            let Ok(_turn) = gate.acquire_owned().await else {
                return;
            };
            resync_one(&deps, workspace, &kind, &id, &plan, principal.as_deref()).await;
        });
    }
    while running.join_next().await.is_some() {}
}

/// [`resync`] of one place.
async fn resync_one(
    deps: &Deps,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
    plan: &str,
    principal: Option<&str>,
) {
    let Some(source) = deps.sources.get(kind) else {
        return;
    };
    let lock = deps.locks.of(workspace, kind, id);
    let _place = lock.lock().await;
    let map = match aliases(&deps.pool, workspace, kind, id, None).await {
        Ok(map) => map,
        Err(e) => {
            tracing::warn!(%kind, %id, error = %e, "discovery: a place's alias map could not be read");
            return;
        }
    };
    match tokio::time::timeout(
        RESYNC_TIMEOUT,
        source.sync_aliases(workspace, id, &map, plan, principal),
    )
    .await
    {
        Ok(Ok(synced)) => {
            if let Err(e) = answered(deps, workspace, (kind, id), &map, &synced).await {
                tracing::warn!(%kind, %id, error = %e, "discovery: a place's answer to its alias map could not be kept");
            }
        }
        Ok(Err(e)) => {
            tracing::info!(%kind, %id, error = %e, "discovery: a place did not take its alias map now; it is sent before its next act");
        }
        Err(_) => {
            tracing::info!(%kind, %id, "discovery: a place did not take its alias map in time; it is sent before its next act");
        }
    }
}

/// The input of `discovery.act` and `discovery.inspect`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActInput {
    pub(crate) adoption: String,
    pub(crate) verb: String,
    #[serde(default)]
    pub(crate) args: Value,
    /// The caller's name for this act: the same name is the same act.
    #[serde(default)]
    pub(crate) request: Option<String>,
}

/// The most adoptions `discovery.place_answered` names of each list (the rest are counted).
const MAX_ANSWERED_IDS: usize = 100;

/// Keeps a place's answer to the map `map`, in a transaction of its own: what it offers now, when
/// it says, and, for each adoption of the map, why it dropped it (or that it took it). A change is
/// announced as `discovery.place_answered`, with an audit row of the platform's own. Returns what
/// the place offers now: what it said, else what it said last.
pub(crate) async fn answered(
    deps: &Deps,
    workspace: WorkspaceId,
    (source_kind, source_id): (&str, &str),
    map: &AliasMap,
    synced: &Synced,
) -> Result<Option<InPlaceOffer>, OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let offer_changed = match &synced.offer {
        Some(offer) => store::keep_offer(&mut tx, workspace, source_kind, source_id, offer).await?,
        None => false,
    };
    let resources: Vec<String> = map.aliases.iter().map(|a| a.resource.clone()).collect();
    let whys: Vec<Option<String>> = map
        .aliases
        .iter()
        .map(|a| synced.refused(&a.resource).map(str::to_owned))
        .collect();
    let changed = sqlx::query(
        "UPDATE p_discovery.adoptions a
            SET place_refused = r.why,
                place_refused_at = CASE WHEN r.why IS NULL THEN NULL ELSE now() END
           FROM unnest($4::text[], $5::text[]) AS r(resource, why)
          WHERE a.workspace_id = $1 AND a.source_kind = $2 AND a.source_id = $3
            AND a.released_at IS NULL AND coalesce(a.resource, a.id) = r.resource
            AND a.place_refused IS DISTINCT FROM r.why
      RETURNING a.id, r.why IS NOT NULL AS refused",
    )
    .bind(workspace.to_string())
    .bind(source_kind)
    .bind(source_id)
    .bind(&resources)
    .bind(&whys)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let mut refused = Vec::new();
    let mut cleared = Vec::new();
    for row in &changed {
        let id: String = row.try_get("id").map_err(pg)?;
        if row.try_get::<bool, _>("refused").map_err(pg)? {
            refused.push(id);
        } else {
            cleared.push(id);
        }
    }
    if offer_changed || !refused.is_empty() || !cleared.is_empty() {
        let fields = json!({
            "id": source_id,
            "source_kind": source_kind,
            "source_id": source_id,
            "allows": synced.offer.as_ref().map(|offer| offer.allows.as_str()),
            "refused": refused.iter().take(MAX_ANSWERED_IDS).collect::<Vec<_>>(),
            "cleared": cleared.iter().take(MAX_ANSWERED_IDS).collect::<Vec<_>>(),
        });
        let mut audited = fields.clone();
        audited["refused_count"] = json!(refused.len());
        audited["cleared_count"] = json!(cleared.len());
        store::audit(
            &mut tx,
            &Principal::System,
            workspace,
            "discovery.place_answered",
            source_id,
            audited,
        )
        .await?;
        store::announce(&mut tx, workspace, "discovery.place_answered", fields).await?;
    }
    let offer = match &synced.offer {
        Some(offer) => Some(offer.clone()),
        None => store::place_offer(&mut tx, workspace, source_kind, source_id).await?,
    };
    tx.commit().await.map_err(pg)?;
    Ok(offer)
}

/// Why the place does not carry out `verb` on a thing of `kind` now, in the source's words; `None`
/// when it does, or when the source's verbs are its own. A place whose source takes its verbs from
/// the place and that never said offers nothing.
fn not_offered(
    source: &dyn DiscoverySource,
    kind: &str,
    verb: Verb,
    offer: Option<&InPlaceOffer>,
) -> Option<String> {
    if !source.verbs_from_place() {
        return None;
    }
    let offer = offer.cloned().unwrap_or_default();
    (!offer.offers(kind, verb)).then(|| source.not_offered_by(kind, verb, &offer))
}

/// Why a place whose source takes its verbs from the place, and that cannot take an alias map at
/// all, does not carry out `verb` on a thing of `kind`, in the source's words, by what it said last
/// (`said`): one that said what its owner allows has adopted things off now (reading for `status`,
/// control for `stop`); one that never said is older than the setting.
fn cannot_take_maps(
    source: &dyn DiscoverySource,
    kind: &str,
    verb: Verb,
    said: Option<&InPlaceOffer>,
) -> String {
    let allows = if said.is_some_and(|offer| !offer.allows.is_empty()) {
        "off"
    } else {
        ""
    };
    source.not_offered(kind, verb, allows)
}

/// What the place `kind:id` said last that it carries out in place; `None` when it never said, or
/// when that cannot be read now (said in the log).
async fn last_said(
    deps: &Deps,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Option<InPlaceOffer> {
    let read = async {
        let mut conn = deps.pool.acquire().await.map_err(pg)?;
        store::place_offer(&mut conn, workspace, kind, id).await
    };
    read.await.unwrap_or_else(|e| {
        tracing::warn!(place = %id, error = %e, "discovery: what a place said last could not be read");
        None
    })
}

/// The adoption an act names, as the act reads it.
#[derive(Clone)]
struct Adopted {
    resource: String,
    source_kind: String,
    source_id: String,
    key: String,
    /// Its item's kind.
    kind: String,
    verbs: Vec<String>,
    /// Its item went from the place (the last scans did not find it).
    gone: bool,
}

/// Reads the active adoption `adoption` of `workspace`; `None` when there is none.
async fn adopted(
    pool: &sqlx::PgPool,
    workspace: WorkspaceId,
    adoption: &str,
) -> Result<Option<Adopted>, OneError> {
    let row = sqlx::query(
        "SELECT coalesce(a.resource, a.id) AS resource, a.source_kind, a.source_id, a.item_key,
                i.kind, a.verbs, i.gone_at IS NOT NULL AS gone
           FROM p_discovery.adoptions a
           JOIN p_discovery.items i ON i.id = a.item_id
          WHERE a.id = $1 AND a.workspace_id = $2 AND a.released_at IS NULL",
    )
    .bind(adoption)
    .bind(workspace.to_string())
    .fetch_optional(pool)
    .await
    .map_err(pg)?;
    row.map(|row| {
        Ok(Adopted {
            resource: row.try_get("resource").map_err(pg)?,
            source_kind: row.try_get("source_kind").map_err(pg)?,
            source_id: row.try_get("source_id").map_err(pg)?,
            key: row.try_get("item_key").map_err(pg)?,
            kind: row.try_get("kind").map_err(pg)?,
            verbs: row.try_get("verbs").map_err(pg)?,
            gone: row.try_get("gone").map_err(pg)?,
        })
    })
    .transpose()
}

/// `discovery.act` and `discovery.inspect`: one verb on one adopted item.
pub(crate) async fn act(
    deps: &Deps,
    cx: &ActionContext,
    input: ActInput,
) -> Result<Value, OneError> {
    let adoption = input.adoption.clone();
    let missing = || OneError::not_found(format!("adoption `{}`", input.adoption));
    if !ids::valid(&adoption, ids::ADOPTION) {
        return Err(missing());
    }
    let verb = Verb::parse(&input.verb)
        .ok_or_else(|| errors::invalid(&format!("`{}` is not a verb", input.verb)))?;
    if let Some(request) = &input.request
        && (request.is_empty()
            || request.len() > MAX_REQUEST
            || !request.chars().all(|c| c.is_ascii_graphic()))
    {
        return Err(errors::invalid(
            "request is 1 to 64 printable characters without spaces",
        ));
    }
    let found = adopted(&deps.pool, cx.workspace, &adoption)
        .await?
        .ok_or_else(missing)?;
    if !verb.read_only() {
        deps.tenancy
            .authorize(&cx.principal, cx.workspace, OPERATE)
            .await?;
    }
    if !found.verbs.iter().any(|v| v == verb.as_str()) {
        let answers = if found.verbs.is_empty() {
            "none".to_owned()
        } else {
            found.verbs.join(", ")
        };
        return Err(errors::refuse(
            Reason::VerbUnavailable,
            &format!(
                "`{}` is not among the verbs this adoption answers to at its place ({answers})",
                verb.as_str()
            ),
        ));
    }
    if found.gone {
        // Not in its place's map either: nothing there to act on until a scan finds it again.
        return Err(errors::refuse(
            Reason::SourceRefused,
            "the adopted object went from its place: scan again",
        ));
    }
    let source = deps.sources.get(&found.source_kind).ok_or_else(|| {
        errors::refuse(
            Reason::SourceUnsupported,
            &format!(
                "the `{}` source is not available in this installation",
                found.source_kind
            ),
        )
    })?;
    // The rest runs in a task of its own, so a caller that goes away cannot cut a verb off
    // between its `asked` and its `answered` rows.
    let (deps, cx) = (deps.clone(), cx.clone());
    let place = (found.source_kind, found.source_id);
    tokio::spawn(async move { carry(&deps, &cx, &adoption, place, verb, input, source).await })
        .await
        .map_err(|e| OneError::internal(format!("the act's task stopped: {e}")))?
}

/// Steps 4 to 6 of an act (see the module's documentation), under the place's lock.
async fn carry(
    deps: &Deps,
    cx: &ActionContext,
    adoption: &str,
    (source_kind, source_id): (String, String),
    verb: Verb,
    input: ActInput,
    source: Arc<dyn DiscoverySource>,
) -> Result<Value, OneError> {
    let lock = deps.locks.of(cx.workspace, &source_kind, &source_id);
    let _place = lock.lock().await;
    // Released while this act waited for the place: not adopted any more.
    let found = adopted(&deps.pool, cx.workspace, adoption)
        .await?
        .ok_or_else(|| OneError::not_found(format!("adoption `{adoption}`")))?;
    let principal = who(&cx.principal);
    // The plan the place needs: the adoption's id for now (see the module's documentation).
    let plan = adoption.to_owned();
    let mut action = Action::new(found.key.clone(), verb, input.args)
        .with_resource(found.resource.clone())
        .with_principal(principal.clone())
        .with_plan(plan.clone());
    if let Some(request) = &input.request {
        action = action.with_key(format!("{adoption}:{}:{request}", verb.as_str()));
    }
    let map = aliases(
        &deps.pool,
        cx.workspace,
        &found.source_kind,
        &found.source_id,
        Some(adoption),
    )
    .await?;
    record(deps, cx, adoption, &found, verb, None).await?;
    let answer = ask(
        deps,
        source.as_ref(),
        cx.workspace,
        &found,
        &map,
        &plan,
        &principal,
        &action,
    )
    .await;
    let outcome = match &answer {
        Ok(_) => "ok",
        Err(Refusal::Aliases(_)) => Reason::AliasesRefused.as_str(),
        Err(Refusal::Source(SourceError::NotFound)) => "source_not_found",
        Err(Refusal::Source(e)) => errors::source_reason(e).0.as_str(),
    };
    // The verb was asked and its row says so; a failure to record the answer does not turn the
    // place's answer into an error.
    if let Err(e) = record(deps, cx, adoption, &found, verb, Some(outcome)).await {
        tracing::error!(%adoption, error = %e, "discovery: an act's outcome could not be recorded");
    }
    match answer {
        Ok(value) => Ok(value),
        Err(Refusal::Aliases(why)) => Err(errors::refuse(
            Reason::AliasesRefused,
            &format!(
                "the place will not act on this adopted object, so `{}` was not asked for: {}",
                verb.as_str(),
                why.chars().take(MAX_REASONS).collect::<String>()
            ),
        )),
        Err(Refusal::Source(e)) => Err(errors::from_source(&e)),
    }
}

/// Hands the place of `found` its alias map, keeps its answer ([`answered`]), then asks it for
/// `action` unless the answer says it will not carry it out; no transaction is open across either
/// call.
#[allow(
    clippy::too_many_arguments,
    reason = "one act's parts, each named where it is read"
)]
async fn ask(
    deps: &Deps,
    source: &dyn DiscoverySource,
    workspace: WorkspaceId,
    found: &Adopted,
    map: &AliasMap,
    plan: &str,
    principal: &str,
    action: &Action,
) -> Result<Value, Refusal> {
    let id = found.source_id.as_str();
    let late = |what: &str| SourceError::Offline(format!("the place did not {what} in time"));
    let synced = tokio::time::timeout(
        SYNC_TIMEOUT,
        source.sync_aliases(workspace, id, map, plan, Some(principal)),
    )
    .await
    .unwrap_or_else(|_| Err(late("take its alias map")));
    match synced {
        Ok(synced) => {
            // What the place said is kept even when the verb is not asked for; failing to keep
            // it does not change what the place answers now.
            let offer = match answered(deps, workspace, (&found.source_kind, id), map, &synced)
                .await
            {
                Ok(offer) => offer,
                Err(e) => {
                    tracing::warn!(place = %id, error = %e, "discovery: a place's answer to its alias map could not be kept");
                    synced.offer.clone()
                }
            };
            // The place dropped this adoption from its map: it will not act on it.
            if let Some(why) = synced.refused(&found.resource) {
                return Err(Refusal::Aliases(why.to_owned()));
            }
            // A verb the place does not carry out now is refused here, never sent.
            if let Some(why) = not_offered(source, &found.kind, action.verb, offer.as_ref()) {
                return Err(Refusal::Source(SourceError::Unsupported(why)));
            }
            send(source, workspace, id, action).await
        }
        // A place that says its own verbs and cannot take a map now offers nothing: the verb is
        // not sent, and the source says why by what the place said last ([`cannot_take_maps`]).
        Err(SourceError::Unsupported(_)) if source.verbs_from_place() => {
            let said = last_said(deps, workspace, &found.source_kind, id).await;
            Err(Refusal::Source(SourceError::Unsupported(cannot_take_maps(
                source,
                &found.kind,
                action.verb,
                said.as_ref(),
            ))))
        }
        // Another source's place that cannot take a map now acts on no adopted object; asking it
        // for the verb brings back what is missing for that verb.
        Err(SourceError::Unsupported(_)) => send(source, workspace, id, action).await,
        // An older place would not take its map whole: the verb is not asked for, and the person
        // reads the place's reasons.
        Err(SourceError::Refused(why)) => Err(Refusal::Aliases(why)),
        Err(e) => Err(Refusal::Source(e)),
    }
}

/// Asks the place `id` for `action`.
async fn send(
    source: &dyn DiscoverySource,
    workspace: WorkspaceId,
    id: &str,
    action: &Action,
) -> Result<Value, Refusal> {
    tokio::time::timeout(ACT_TIMEOUT, source.act(workspace, id, action))
        .await
        .unwrap_or_else(|_| {
            // Asked, and no answer: a change may have happened; a read may be asked again.
            let why = "the place did not answer in time".to_owned();
            Err(if action.verb.read_only() {
                SourceError::Offline(why)
            } else {
                SourceError::Unconfirmed(why)
            })
        })
        .map_err(Refusal::Source)
}

/// The most characters of a place's reasons for refusing its alias map that an answer carries.
const MAX_REASONS: usize = 2_000;

/// Why an act has no answer.
enum Refusal {
    /// The place dropped this adoption from its alias map (or refused the map whole), saying
    /// why; the verb was not asked for.
    Aliases(String),
    /// The place's answer to the verb (or to the map: offline, failed).
    Source(SourceError),
}

/// An audit row of an act: `asked` before the place is asked (`outcome` `None`), `answered`
/// after, with `discovery.acted` for a verb that changes what runs. Each in a short transaction
/// of its own.
async fn record(
    deps: &Deps,
    cx: &ActionContext,
    adoption: &str,
    adopted: &Adopted,
    verb: Verb,
    outcome: Option<&str>,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let mut fields = json!({
        "id": adoption,
        "key": adopted.key,
        "verb": verb.as_str(),
        "phase": if outcome.is_some() { "answered" } else { "asked" },
        "source_kind": adopted.source_kind,
        "source_id": adopted.source_id,
    });
    if let Some(outcome) = outcome {
        fields["outcome"] = json!(outcome);
    }
    let mut audited = fields.clone();
    audited["surface"] = json!(surface(&cx.principal));
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "discovery.act",
        adoption,
        audited,
    )
    .await?;
    if outcome.is_some() && !verb.read_only() {
        store::announce(&mut tx, cx.workspace, "discovery.acted", fields).await?;
    }
    tx.commit().await.map_err(pg)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use ever_one_core::WorkspaceId;
    use ever_one_discovery_api::{
        DiscoverySource, InPlaceOffer, Inventory, ScanRequest, SourceError, SourceRef, Verb,
    };

    use super::{cannot_take_maps, entry, native, not_offered};

    /// A source whose verbs are its places' own, or not.
    struct Place(bool);

    #[async_trait]
    impl DiscoverySource for Place {
        fn kind(&self) -> &'static str {
            "place"
        }
        fn title(&self) -> &'static str {
            "Places"
        }
        async fn list(&self, _: WorkspaceId) -> Result<Vec<SourceRef>, SourceError> {
            Ok(Vec::new())
        }
        async fn scan(
            &self,
            _: WorkspaceId,
            _: &str,
            _: &ScanRequest,
        ) -> Result<Inventory, SourceError> {
            Err(SourceError::NotFound)
        }
        fn verbs_from_place(&self) -> bool {
            self.0
        }
        fn not_offered(&self, kind: &str, verb: Verb, allows: &str) -> String {
            format!("{allows}: no {} on a {kind}", verb.as_str())
        }
        fn not_offered_by(&self, kind: &str, verb: Verb, offer: &InPlaceOffer) -> String {
            if offer.unlogged {
                format!("unlogged: no {} on a {kind}", verb.as_str())
            } else {
                self.not_offered(kind, verb, &offer.allows)
            }
        }
    }

    /// A verb the place does not offer is refused before it is sent, with the source's words; a
    /// source whose verbs are its own is never narrowed. The source is given all the place said, so
    /// it can say why control offers less.
    #[test]
    fn a_verb_the_place_does_not_offer_is_refused_with_the_sources_words() {
        let place: Arc<dyn DiscoverySource> = Arc::new(Place(true));
        let read = InPlaceOffer {
            allows: "read".into(),
            verbs: [(
                "container".to_owned(),
                vec!["status".to_owned(), "logs".to_owned()],
            )]
            .into(),
            ..InPlaceOffer::default()
        };
        let unlogged = InPlaceOffer {
            allows: "control".into(),
            unlogged: true,
            ..read.clone()
        };
        assert_eq!(
            not_offered(place.as_ref(), "container", Verb::Stop, Some(&unlogged)),
            Some("unlogged: no stop on a container".to_owned())
        );
        assert_eq!(
            not_offered(place.as_ref(), "container", Verb::Stop, Some(&read)),
            Some("read: no stop on a container".to_owned())
        );
        // Control: what it offers passes.
        assert_eq!(
            not_offered(place.as_ref(), "container", Verb::Logs, Some(&read)),
            None
        );
        // Another kind it offers nothing for, and a place that never said: nothing passes.
        assert!(not_offered(place.as_ref(), "unit", Verb::Status, Some(&read)).is_some());
        assert_eq!(
            not_offered(place.as_ref(), "container", Verb::Status, None),
            Some(": no status on a container".to_owned())
        );
        // A source whose verbs are its own: never narrowed.
        let own: Arc<dyn DiscoverySource> = Arc::new(Place(false));
        assert_eq!(
            not_offered(own.as_ref(), "container", Verb::Stop, None),
            None
        );
    }

    /// A place that cannot take an alias map at all is told why by
    /// what it said last: its owner turned adopted things off when it said what its owner allows,
    /// it is too old when it never said.
    #[test]
    fn a_place_that_takes_no_map_is_told_why_by_what_it_said_last() {
        let place = Place(true);
        let said = |allows: &str| InPlaceOffer {
            allows: allows.into(),
            ..InPlaceOffer::default()
        };
        let too_old = ": no stop on a container".to_owned();
        assert_eq!(
            cannot_take_maps(&place, "container", Verb::Stop, None),
            too_old
        );
        assert_eq!(
            cannot_take_maps(&place, "container", Verb::Stop, Some(&said(""))),
            too_old
        );
        for allows in ["off", "read", "control"] {
            assert_eq!(
                cannot_take_maps(&place, "container", Verb::Stop, Some(&said(allows))),
                "off: no stop on a container",
                "{allows}"
            );
        }
    }

    #[test]
    fn an_alias_names_the_object_by_its_own_name_at_the_place() {
        assert_eq!(native("unit", "unit:nginx.service"), "nginx.service");
        assert_eq!(native("container", "container:shop-web-1"), "shop-web-1");
        assert_eq!(native("stack", "stack:shop"), "shop");
        // A key of another kind keeps itself whole (never a stranger's name cut short).
        assert_eq!(native("unit", "container:x"), "container:x");
        assert_eq!(native("unit", "unitx:y"), "unitx:y");
    }

    #[test]
    fn an_entry_is_left_out_unless_its_name_is_exactly_a_key_the_place_can_match() {
        // Control: a plain name is an entry.
        let ok = entry("adp_1".into(), "unit".into(), "unit:nginx.service").unwrap();
        assert_eq!(
            (ok.resource.as_str(), ok.native.as_str()),
            ("adp_1", "nginx.service")
        );
        // A key of another kind would name a different object: left out.
        assert!(entry("adp_2".into(), "unit".into(), "container:x").is_none());
        // A name longer than an alias field: left out.
        let long = format!("container:{}", "x".repeat(300));
        assert!(entry("adp_3".into(), "container".into(), &long).is_none());
        // A key that is not printable as it is (a space): the place cannot match it to one item.
        assert!(entry("adp_4".into(), "container".into(), "container:a b").is_none());
    }
}
