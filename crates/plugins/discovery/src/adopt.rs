//! Adoption in place (spec 080 decisions 20–25): `discovery.plan`, `discovery.adopt`,
//! `discovery.release`.
//!
//! Adopting is a record on the platform's side, and nothing else: **effect none**. Nothing at
//! the place is created, changed, restarted or relabelled; after the record is written the place
//! is only handed its new alias map (the objects it may act on), best effort. The
//! plan says, per chosen item, the name it gets, what changes at the place (nothing), the verbs it
//! will answer to there (the kind's verbs that its source can carry out), what comes with it (a
//! stack's containers) and the notes to read first. An item adopted with an observe-only manager
//! (started by hand, or by a manager the platform has no adapter for) answers to `status` only,
//! and the plan names each missing verb and why (decision 24).
//!
//! What may be adopted at all is one predicate ([`admission::refusal`]), the one a server's agent
//! applies to the alias map it is handed: what Ever One manages, a part of the system and a part of
//! the host itself are refused up front, with the reason. At a place whose source takes its verbs
//! from the place (a server's agent), the plan offers only what the place last said it carries out
//! in place; each other verb of the kind is `missing` with `not_offered` and the source's words for
//! what would allow it (`detail`). The adoption records every verb the plan could offer, so a place
//! whose owner allows more later answers to it without adopting again; what it answers to now
//! follows the place.
//!
//! Releasing ends an adoption and keeps it as history; the place is not touched either.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_discovery_api::admission::{self, Candidate};
use ever_one_discovery_api::inventory::is_bidi_control;
use ever_one_discovery_api::{AdoptionPlan, Effect, InPlaceOffer, Sources, Verb};
use ever_one_plugin_api::ActionContext;
use ever_one_resources_api::labels::{self, Labels, RUNS_ON};
use ever_one_resources_api::model::BUILT_IN_ENVIRONMENTS;
use ever_one_resources_api::slots::{OwnedBy, OwnedResource};
use serde_json::{Value, json};
use sqlx::Row;

use crate::errors::{self, Reason};
use crate::store::{self, pg};
use crate::{Deps, ids};

/// The most items one plan or adoption request carries (decision 29).
pub(crate) const MAX_ITEMS: usize = 200;

/// The note an observe-only item carries (the roles refiner's code).
const OBSERVE_ONLY: &str = "manager.observe_only";

/// One chosen item, as the plan reads it.
#[derive(Debug, Clone)]
pub(crate) struct Chosen {
    pub(crate) id: String,
    pub(crate) source_kind: String,
    pub(crate) source_id: String,
    pub(crate) key: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) managed: bool,
    /// The class of its role, when a refiner gave it one.
    pub(crate) class: Option<String>,
    pub(crate) gone: bool,
    pub(crate) adopted: bool,
    pub(crate) notes: Vec<(String, Value)>,
    pub(crate) includes: Vec<String>,
}

/// Why one chosen item cannot be adopted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// It went from its place.
    Gone,
    /// It already belongs to Ever One (its ownership labels are on it).
    Managed,
    /// Its role is a part of the system (a cluster's own components, the platform's agents).
    PartOfTheSystem,
    /// A part of the host itself (remote access, the firewall, the service manager, …).
    Protected,
    /// No plugin registered its kind.
    KindUnknown,
    /// Its kind only describes other items (a listener, a network).
    NotAdoptable,
    /// It is adopted already: by itself, or as part of an adopted stack.
    AlreadyAdopted,
    /// Another item of the same request brings it along (a container named with its stack).
    ComesWith,
}

impl Refusal {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Gone => "item_gone",
            Self::Managed => admission::Refusal::Managed.code(),
            Self::PartOfTheSystem => admission::Refusal::PartOfTheSystem.code(),
            Self::Protected => admission::Refusal::Protected.code(),
            Self::KindUnknown => "kind_unknown",
            Self::NotAdoptable => "not_adoptable",
            Self::AlreadyAdopted => "already_adopted",
            Self::ComesWith => "comes_with",
        }
    }

    /// Why, in words, for what the shared predicate refuses ([`admission::Refusal::why`]).
    pub(crate) const fn detail(self) -> Option<&'static str> {
        match self {
            Self::Managed => Some(admission::Refusal::Managed.why()),
            Self::PartOfTheSystem => Some(admission::Refusal::PartOfTheSystem.why()),
            Self::Protected => Some(admission::Refusal::Protected.why()),
            _ => None,
        }
    }
}

/// A verb the item's kind has that it will not answer to here, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Missing {
    pub(crate) verb: Verb,
    /// `source_cannot` (its source cannot carry it out in place yet), `not_offered` (its place
    /// does not carry it out now: its owner does not allow it, or its agent cannot there),
    /// `observe_only` (what keeps it running is not a manager the platform can drive),
    /// `source_unavailable` (the source's plugin is off).
    pub(crate) why: &'static str,
}

/// What the plan of one item says, before it is shown.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Planned {
    pub(crate) plan: AdoptionPlan,
    pub(crate) missing: Vec<Missing>,
}

/// The plan of one chosen item, or why it cannot be adopted. Pure: the kind, the verbs the
/// source can carry out and, at a place whose source takes its verbs from the place, the verbs
/// the place offers for the item's kind (`offered`) are given.
pub(crate) fn plan_one(
    chosen: &Chosen,
    kind: Option<ever_one_discovery_api::KindSpec>,
    source_verbs: Option<&[Verb]>,
    offered: Option<&[Verb]>,
) -> Result<Planned, Refusal> {
    if chosen.gone {
        return Err(Refusal::Gone);
    }
    // The predicate a server's agent applies to its alias map, applied up front.
    match admission::refusal(&Candidate::new(
        &chosen.kind,
        &chosen.key,
        chosen.managed,
        chosen.class.as_deref(),
    )) {
        Some(admission::Refusal::Managed) => return Err(Refusal::Managed),
        Some(admission::Refusal::PartOfTheSystem) => return Err(Refusal::PartOfTheSystem),
        Some(admission::Refusal::Protected) => return Err(Refusal::Protected),
        None => {}
    }
    let Some(kind) = kind else {
        return Err(Refusal::KindUnknown);
    };
    if !kind.adoptable {
        return Err(Refusal::NotAdoptable);
    }
    if chosen.adopted {
        return Err(Refusal::AlreadyAdopted);
    }
    let observe_only = chosen.notes.iter().any(|(code, _)| code == OBSERVE_ONLY);
    let mut verbs = Vec::new();
    let mut missing = Vec::new();
    for verb in kind.verbs {
        // Observe-only before not offered: a verb the item never answers to is not recorded as
        // one its place may offer later (decision 24).
        let why = match source_verbs {
            None => Some("source_unavailable"),
            Some(can) if !can.contains(verb) => Some("source_cannot"),
            Some(_) if observe_only && *verb != Verb::Status => Some("observe_only"),
            Some(_) if offered.is_some_and(|offered| !offered.contains(verb)) => {
                Some("not_offered")
            }
            Some(_) => None,
        };
        match why {
            None => verbs.push(*verb),
            Some(why) => missing.push(Missing { verb: *verb, why }),
        }
    }
    Ok(Planned {
        plan: AdoptionPlan {
            item: chosen.key.clone(),
            kind: chosen.kind.clone(),
            name: chosen.name.clone(),
            effect: Effect::None,
            verbs,
            includes: chosen.includes.clone(),
            notes: chosen.notes.iter().map(|(code, _)| code.clone()).collect(),
        },
        missing,
    })
}

/// FNV-1a over the plans' JSON: a change detector the adopt request can name, so a person
/// adopts exactly the plan they saw.
fn digest(plans: &[Value]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in Value::Array(plans.to_vec()).to_string().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// SQL that holds when the item row `t` is adopted now: by an adoption of its own, or as one of
/// the `includes` of an active adoption at the same place (a stack's container).
fn adopted_sql(t: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM p_discovery.adoptions a
                  WHERE a.released_at IS NULL
                    AND (a.item_id = {t}.id
                         OR (a.workspace_id = {t}.workspace_id AND a.source_kind = {t}.source_kind
                             AND a.source_id = {t}.source_id AND {t}.key = ANY(a.includes))))"
    )
}

/// Reads the chosen items of `workspace` (in the order asked, once each). Any id that is not an
/// item of this workspace makes the whole request not found.
async fn chosen(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    asked: &[String],
    lock: bool,
) -> Result<Vec<Chosen>, OneError> {
    let mut wanted: Vec<String> = Vec::new();
    for id in asked {
        if !ids::valid(id, ids::ITEM) {
            return Err(OneError::not_found(format!("item `{id}`")));
        }
        if !wanted.contains(id) {
            wanted.push(id.clone());
        }
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT i.id, i.source_kind, i.source_id, i.key, i.kind, i.name, i.managed, i.class,
                i.notes,
                i.gone_at IS NOT NULL AS gone,
                ({ADOPTED_I}) AS adopted,
                ARRAY(SELECT p.key FROM p_discovery.items p
                       WHERE p.workspace_id = i.workspace_id AND p.source_kind = i.source_kind
                         AND p.source_id = i.source_id AND p.gone_at IS NULL
                         AND p.links @> jsonb_build_array(jsonb_build_object('rel', 'part_of', 'to', i.key))
                         AND NOT ({ADOPTED_P})
                       ORDER BY p.key) AS includes
           FROM p_discovery.items i
          WHERE i.workspace_id = $1 AND i.id = ANY($2){}",
        if lock { " FOR UPDATE OF i" } else { "" },
        ADOPTED_I = adopted_sql("i"),
        ADOPTED_P = adopted_sql("p"),
    )))
    .bind(workspace.to_string())
    .bind(&wanted)
    .fetch_all(&mut *conn)
    .await
    .map_err(pg)?;
    let mut by_id: BTreeMap<String, Chosen> = BTreeMap::new();
    for r in &rows {
        let notes: Value = r.try_get("notes").map_err(pg)?;
        let notes = notes.as_array().map_or_default(|all| {
            all.iter()
                .filter_map(|n| {
                    n["code"]
                        .as_str()
                        .map(|c| (c.to_owned(), n["data"].clone()))
                })
                .collect()
        });
        let id: String = r.try_get("id").map_err(pg)?;
        by_id.insert(
            id.clone(),
            Chosen {
                id,
                source_kind: r.try_get("source_kind").map_err(pg)?,
                source_id: r.try_get("source_id").map_err(pg)?,
                key: r.try_get("key").map_err(pg)?,
                kind: r.try_get("kind").map_err(pg)?,
                name: r.try_get("name").map_err(pg)?,
                managed: r.try_get("managed").map_err(pg)?,
                class: r.try_get("class").map_err(pg)?,
                gone: r.try_get("gone").map_err(pg)?,
                adopted: r.try_get("adopted").map_err(pg)?,
                notes,
                includes: r.try_get("includes").map_err(pg)?,
            },
        );
    }
    wanted
        .iter()
        .map(|id| {
            by_id
                .remove(id)
                .ok_or_else(|| OneError::not_found(format!("item `{id}`")))
        })
        .collect()
}

/// What each place of `chosen` last said it carries out in place.
async fn offers_of(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    chosen: &[Chosen],
) -> Result<HashMap<(String, String), InPlaceOffer>, OneError> {
    let mut places: Vec<(String, String)> = chosen
        .iter()
        .map(|c| (c.source_kind.clone(), c.source_id.clone()))
        .collect();
    places.sort();
    places.dedup();
    store::place_offers(conn, workspace, &places).await
}

/// The plans of `chosen`: the plan views, the refusals, and their digest. `offers` is what each
/// place last said it carries out in place ([`offers_of`]).
fn plans(
    deps: &Deps,
    chosen: &[Chosen],
    offers: &HashMap<(String, String), InPlaceOffer>,
) -> (Vec<Value>, Vec<Value>, String) {
    let mut planned = Vec::new();
    let mut refused = Vec::new();
    for item in chosen {
        // A member named with its stack: refused, not folded in, so a request says exactly what
        // it adopts (the stack's plan lists the member under `includes`).
        if let Some(stack) = chosen.iter().find(|other| {
            other.id != item.id
                && other.source_kind == item.source_kind
                && other.source_id == item.source_id
                && other.includes.contains(&item.key)
        }) {
            refused.push(json!({
                "item_id": item.id, "item": item.key, "kind": item.kind,
                "reason": Refusal::ComesWith.as_str(), "with": stack.key,
            }));
            continue;
        }
        let source = deps.sources.get(&item.source_kind);
        let source_verbs = source.as_ref().map(|s| s.verbs(&item.kind));
        // At a place whose source takes its verbs from the place: what it last said it carries
        // out (nothing, until it says).
        let offer = source.as_ref().filter(|s| s.verbs_from_place()).map(|_| {
            offers
                .get(&(item.source_kind.clone(), item.source_id.clone()))
                .cloned()
                .unwrap_or_default()
        });
        let offered = offer.as_ref().map(|offer| offer.verbs(&item.kind));
        match plan_one(
            item,
            deps.kinds.get(&item.kind),
            source_verbs.as_deref(),
            offered.as_deref(),
        ) {
            Ok(p) => {
                let mut view = serde_json::to_value(&p.plan).unwrap_or_else(|_| json!({}));
                view["item_id"] = json!(item.id);
                view["source_kind"] = json!(item.source_kind);
                view["source_id"] = json!(item.source_id);
                view["missing"] = Value::Array(
                    p.missing
                        .iter()
                        .map(|m| {
                            let mut missing = json!({ "verb": m.verb.as_str(), "why": m.why });
                            // What would allow it, in the source's words.
                            if m.why == "not_offered"
                                && let (Some(source), Some(offer)) = (&source, &offer)
                            {
                                missing["detail"] =
                                    json!(source.not_offered_by(&item.kind, m.verb, offer));
                            }
                            missing
                        })
                        .collect(),
                );
                // Why the source cannot do more yet, in its own words (a cluster's items answer
                // to `status` only until the Kubernetes target carries their control).
                if p.missing.iter().any(|m| m.why == "source_cannot")
                    && let Some(note) = source.as_ref().and_then(|s| s.verbs_note(&item.kind))
                {
                    view["verbs_note"] = json!(note);
                }
                // What changes at the place, in words a surface can show as they are.
                view["changes_at_place"] = json!("nothing");
                planned.push(view);
            }
            Err(why) => {
                let mut refusal = json!({
                    "item_id": item.id, "item": item.key, "kind": item.kind, "reason": why.as_str()
                });
                // What may never be adopted says why, in words a surface shows as they are.
                if let Some(detail) = why.detail() {
                    refusal["detail"] = json!(detail);
                }
                refused.push(refusal);
            }
        }
    }
    let digest = digest(&planned);
    (planned, refused, digest)
}

/// `discovery.plan`.
pub(crate) async fn plan(
    deps: &Deps,
    workspace: WorkspaceId,
    items: &[String],
) -> Result<Value, OneError> {
    let mut conn = deps.pool.acquire().await.map_err(pg)?;
    let chosen = chosen(&mut conn, workspace, items, false).await?;
    let offers = offers_of(&mut conn, workspace, &chosen).await?;
    let (plans, refused, digest) = plans(deps, &chosen, &offers);
    Ok(json!({ "plans": plans, "refused": refused, "digest": digest }))
}

/// The input of `discovery.adopt`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AdoptInput {
    pub(crate) items: Vec<String>,
    #[serde(default)]
    pub(crate) project: Option<String>,
    #[serde(default)]
    pub(crate) environment: Option<String>,
    /// A name per item id, instead of the item's own.
    #[serde(default)]
    pub(crate) names: BTreeMap<String, String>,
    /// The plan's digest the person saw; the adoption is refused when the plan changed since.
    #[serde(default)]
    pub(crate) digest: Option<String>,
}

fn check_text(what: &str, text: &str, max: usize) -> Result<(), OneError> {
    if text.trim().is_empty() || text.chars().count() > max || text.chars().any(char::is_control) {
        return Err(errors::invalid(&format!(
            "{what} is 1 to {max} printable characters"
        )));
    }
    Ok(())
}

/// How long an adoption may take by default (the setting `adopt_deadline_seconds`), from its
/// start, by the database's clock: it is checked before each resource it makes and again before
/// it records; past it the adoption gives up and removes the resources it made.
pub(crate) const ADOPT_DEADLINE: std::time::Duration = std::time::Duration::from_mins(10);

/// The longest deadline the setting allows. Well under [`crate::sweep::ORPHAN_AFTER`]: the orphan
/// sweep only removes `adopted` resources older than that, so it never takes the resource of an
/// adoption that is still being recorded.
pub(crate) const LONGEST_ADOPT_DEADLINE: std::time::Duration = std::time::Duration::from_mins(15);

/// How many adoptions one team may have under way at once by default (the setting
/// `adoptions_per_workspace`).
pub(crate) const ADOPTIONS_PER_WORKSPACE: usize = 2;

/// The most the setting `adoptions_per_workspace` allows.
pub(crate) const MOST_ADOPTIONS_PER_WORKSPACE: usize = 10;

/// How many adoptions this server may have under way at once by default, all teams together (the
/// setting `adoptions_at_once`). Four hold at most twelve of the default pool of 20
/// ([`CONNECTIONS_PER_ADOPTION`]) and leave eight to everything else.
pub(crate) const ADOPTIONS_AT_ONCE: usize = 4;

/// The most the setting `adoptions_at_once` allows.
pub(crate) const MOST_ADOPTIONS_AT_ONCE: usize = 16;

/// The pooled connections one adoption may hold at once: one for as long as it
/// runs (its guard), and two more while it makes a resource: the creation's transaction, and the
/// project lookup the creation makes inside it (`still_open`, through the projects plugin). When
/// the plugins share one pool (`ONE_DB_ROLES=off`, the default) all three come from it, so seven
/// adoptions at once would want 21 of the default 20 and their creations would time out waiting
/// for a connection.
pub(crate) const CONNECTIONS_PER_ADOPTION: u32 = 3;

/// How many adoptions may be under way at once with the setting `setting` and a pool of `pool`
/// connections: the setting, and never more than a third of the pool (at least one), so the
/// connections adoptions hold at once ([`CONNECTIONS_PER_ADOPTION`]) always fit in it.
pub(crate) fn adoptions_at_once(setting: usize, pool: u32) -> usize {
    let third = usize::try_from(pool / CONNECTIONS_PER_ADOPTION)
        .unwrap_or(usize::MAX)
        .max(1);
    setting.min(third)
}

/// The adoptions under way in this process, per team and in all. Counted in memory, so a request
/// over a limit is refused at once and holds nothing: no pooled connection, no lock.
#[derive(Clone)]
pub(crate) struct InFlight {
    counts: Arc<Mutex<Counts>>,
    per_workspace: usize,
    at_once: usize,
}

/// How many adoptions are under way, in all and per team.
#[derive(Default)]
struct Counts {
    total: usize,
    by_workspace: BTreeMap<WorkspaceId, usize>,
}

impl InFlight {
    /// At most `per_workspace` adoptions of one team and `at_once` in all.
    pub(crate) fn new(per_workspace: usize, at_once: usize) -> Self {
        Self {
            counts: Arc::default(),
            per_workspace,
            at_once,
        }
    }

    /// A place among the adoptions under way for one adoption of `workspace`, given back when
    /// the [`Slot`] is dropped; or a retryable refusal (`too_many_adoptions`) when the team or the
    /// server has as many under way as it may.
    pub(crate) fn take(&self, workspace: WorkspaceId) -> Result<Slot, OneError> {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let mine = counts.by_workspace.get(&workspace).copied().unwrap_or(0);
        if mine >= self.per_workspace {
            return Err(errors::refuse(
                Reason::TooManyAdoptions,
                &format!(
                    "this team has {mine} adoptions under way, as many as it may have at once: \
                     adopt again when one of them is done"
                ),
            ));
        }
        if counts.total >= self.at_once {
            return Err(errors::refuse(
                Reason::TooManyAdoptions,
                &format!(
                    "{} adoptions are under way on this server, as many as it runs at once: \
                     adopt again in a moment",
                    counts.total
                ),
            ));
        }
        counts.total += 1;
        *counts.by_workspace.entry(workspace).or_default() += 1;
        drop(counts);
        Ok(Slot {
            counts: Arc::clone(&self.counts),
            workspace,
        })
    }
}

/// One adoption's place among those under way ([`InFlight::take`]).
pub(crate) struct Slot {
    counts: Arc<Mutex<Counts>>,
    workspace: WorkspaceId,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        counts.total = counts.total.saturating_sub(1);
        if let Some(n) = counts.by_workspace.get_mut(&self.workspace) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                counts.by_workspace.remove(&self.workspace);
            }
        }
    }
}

/// `discovery.adopt`, in a task of its own: a caller who goes away (a dropped connection) does
/// not cut it short between a resource made and its adoption recorded. What a restart cuts short,
/// the orphan sweep removes ([`crate::sweep::Orphans`]).
///
/// Two steps, so that **no transaction id is held while the resources are made**: durable consumers
/// read only below the oldest transaction id still open (`ever_one_db::read_after`), so an id held
/// for the whole adoption would hold back every consumer of every workspace.
///
/// 1. Under the places' advisory locks only (a transaction that reads and takes no id): check the
///    plan, name the places, settle the project, and make each item's resource through the
///    resource model, each in its own short transaction.
/// 2. One short last step in the same transaction: lock the items, check the plan again (a
///    release since the first look can change what a stack brings along), record the adoptions,
///    announce and audit them, and commit.
///
/// A refusal or failure at any point removes the resources made so far ([`unmake`]).
///
/// How many adoptions run at once is bounded per team and in all ([`InFlight`]): one more is
/// refused at once (409 `too_many_adoptions`, retryable) before it asks anything of the database.
pub(crate) async fn adopt(
    deps: &Deps,
    cx: &ActionContext,
    input: AdoptInput,
) -> Result<Value, OneError> {
    check_input(&input)?;
    let slot = deps.in_flight.take(cx.workspace)?;
    let (deps, cx) = (deps.clone(), cx.clone());
    tokio::spawn(async move {
        let answer = adopt_here(&deps, &cx, input).await;
        // Given back once the adoption is over, whether or not its caller is still there.
        drop(slot);
        answer
    })
    .await
    .map_err(|e| OneError::internal(format!("the adoption task stopped: {e}")))?
}

/// The checks of an adoption request that need nothing but the request.
fn check_input(input: &AdoptInput) -> Result<(), OneError> {
    if input.items.is_empty() || input.items.len() > MAX_ITEMS {
        return Err(errors::invalid("items holds 1 to 200 item ids"));
    }
    for (id, name) in &input.names {
        if !input.items.contains(id) {
            return Err(errors::invalid(&format!(
                "names names `{id}`, which is not chosen"
            )));
        }
        check_text("a name", name, 200)?;
    }
    if let Some(p) = &input.project {
        check_text("project", p, 100)?;
    }
    if let Some(e) = &input.environment {
        check_text("environment", e, 63)?;
    }
    Ok(())
}

/// [`adopt`], in the caller's task.
async fn adopt_here(deps: &Deps, cx: &ActionContext, input: AdoptInput) -> Result<Value, OneError> {
    let by = cx
        .principal
        .account()
        .map_or_else(|| "system".to_owned(), |a| a.to_string());
    let workspace = cx.workspace;
    // The adoption's guard: it holds the places' advisory locks and only reads until the last
    // step, so it has no transaction id while the resources are made.
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // One adoption request per place at a time (the place's advisory lock, in a fixed order):
    // a stack and one of its containers adopted side by side cannot both pass the checks, and no
    // scan of the place changes its items meanwhile.
    let places: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT source_kind, source_id FROM p_discovery.items
          WHERE workspace_id = $1 AND id = ANY($2) ORDER BY 1, 2",
    )
    .bind(workspace.to_string())
    .bind(&input.items)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    for (kind, id) in &places {
        // Never waited for: an adoption of the same place may take minutes, and a request queued
        // behind it would hold a pooled connection all that time. With the place's lock, its mark
        // that an adoption holds it, which a scan refused at its claim reads.
        if !store::try_lock_source_to_adopt(&mut tx, workspace, kind, id).await? {
            let _ = tx.rollback().await;
            return Err(errors::refuse(
                Reason::AdoptionUnderWay,
                "an adoption of this place is under way, or its scan is being recorded: \
                 try again when it is done",
            ));
        }
    }
    // The first look, without row locks (a row lock would give the transaction an id).
    let chosen = chosen(&mut tx, workspace, &input.items, false).await?;
    let offers = offers_of(&mut tx, workspace, &chosen).await?;
    let (_, refused, digest) = plans(deps, &chosen, &offers);
    refuse_any(&refused)?;
    if input.digest.as_ref().is_some_and(|d| *d != digest) {
        return Err(errors::refuse(
            Reason::PlanChanged,
            "the items changed since this plan was made: plan again",
        ));
    }
    // Where each place runs, as its source names it (the resources' label), asked before
    // anything is made.
    let places = if deps.resources.is_installed() {
        place_names(deps, workspace, &chosen).await
    } else {
        BTreeMap::new()
    };
    // Where the resources go, settled only once the plan stands (decision 22), and checked before
    // "Imported" is made.
    let home = home(deps, cx, &input, &chosen, &places).await?;
    let request = Request {
        chosen: &chosen,
        input: &input,
        home: home.as_ref(),
        places: &places,
        by: &by,
        digest: &digest,
    };
    // The resources made so far, by item id: removed again if the adoption is not recorded after
    // all.
    let mut made = Vec::new();
    let recorded = match make(deps, cx, &mut tx, &request, &mut made).await {
        Ok(()) => record(deps, cx, &mut tx, &request, &made).await,
        Err(e) => Err(e),
    };
    let views = match recorded {
        Ok(views) => match tx.commit().await {
            Ok(()) => views,
            Err(e) => {
                unmake(deps, cx, &made).await;
                return Err(pg(e));
            }
        },
        Err(e) => {
            let _ = tx.rollback().await;
            unmake(deps, cx, &made).await;
            return Err(e);
        }
    };
    // Each place learns its new alias map in the background, best effort (it is sent before
    // every act anyway).
    crate::act::resync_later(deps, workspace, places_of(&chosen, &views), Some(by));
    Ok(json!({ "adoptions": views }))
}

/// Whether the adoption is still within its deadline (the setting `adopt_deadline_seconds`), by
/// the database's clock: `now()` is when the adoption's transaction began.
async fn in_time(deps: &Deps, tx: &mut sqlx::PgConnection) -> Result<(), OneError> {
    let open: bool =
        sqlx::query_scalar("SELECT clock_timestamp() - now() < make_interval(secs => $1)")
            .bind(deps.settings.adopt_deadline().as_secs_f64())
            .fetch_one(&mut *tx)
            .await
            .map_err(pg)?;
    if open {
        Ok(())
    } else {
        Err(OneError::Conflict(
            "the adoption took too long and was not recorded; adopt again".into(),
        ))
    }
}

/// The project "adopted" resources go to when the request names none (decision 22).
pub(crate) const DEFAULT_PROJECT: &str = "Imported";

/// The slug [`DEFAULT_PROJECT`] makes (the project registry makes it, lower case).
const DEFAULT_SLUG: &str = "imported";

/// The environment they go to when the request names none.
pub(crate) const DEFAULT_ENVIRONMENT: &str = "production";

/// Where an adoption's resources go: a project of the workspace and an environment's name.
#[derive(Debug, Clone)]
struct Home {
    project_id: String,
    project_slug: String,
    environment: String,
}

/// Where the adopted items' resources go (decision 22): "Imported" when the request names no
/// project or names it (`Imported`, `imported`, in any case), made as an app project when
/// missing; else the project whose slug it names, which must be the workspace's. The environment
/// it names, else `production`. Everything that can refuse the request (an environment the
/// project lacks, a resource the model would refuse) is checked before "Imported" is made, so a
/// refusal leaves no project behind. `None` when this
/// build has no resource model or no project registry: the adoption is then a record only, and
/// its id stands for it at its place.
async fn home(
    deps: &Deps,
    cx: &ActionContext,
    input: &AdoptInput,
    chosen: &[Chosen],
    places: &Places,
) -> Result<Option<Home>, OneError> {
    if !deps.resources.is_installed() {
        return Ok(None);
    }
    let asked = input.project.as_deref().map(str::trim);
    let default = asked.is_none_or(|p| p.eq_ignore_ascii_case(DEFAULT_PROJECT));
    let slug = match asked {
        Some(slug) if !default => slug,
        _ => DEFAULT_SLUG,
    };
    let existing = match deps.projects.resolve(cx.workspace, slug).await {
        Ok(project) => Some(project),
        Err(OneError::NotFound(_)) if default => None,
        Err(OneError::NotConfigured(_)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let environment = input
        .environment
        .as_deref()
        .map_or(DEFAULT_ENVIRONMENT, str::trim)
        .to_owned();
    // A built-in environment is made with its project; any other must exist already (so never
    // in a project made now).
    if !BUILT_IN_ENVIRONMENTS.contains(&environment.as_str()) {
        let found = match &existing {
            None => false,
            Some(project) => match deps
                .catalog
                .environment_named(cx.workspace, &project.id, &environment)
                .await
            {
                Ok(found) => found.is_some(),
                // The resource model checks it when it makes the resource.
                Err(OneError::NotConfigured(_)) => true,
                Err(e) => return Err(e),
            },
        };
        if !found {
            return Err(OneError::not_found("environment"));
        }
    }
    preflight(deps, chosen, places)?;
    let project = match existing {
        Some(project) => project,
        None => match deps
            .projects
            .ensure_app(cx.workspace, DEFAULT_PROJECT, &cx.principal)
            .await
        {
            Ok(project) => project,
            Err(OneError::NotConfigured(_)) => return Ok(None),
            Err(e) => return Err(e),
        },
    };
    Ok(Some(Home {
        project_id: project.id,
        project_slug: project.slug,
        environment,
    }))
}

/// The names of the places of the chosen items, by `(source kind, place id)`.
type Places = BTreeMap<(String, String), String>;

/// The spec of the `adopted` resource `item` becomes: the reference to what was found.
fn adopted_spec(item: &Chosen) -> Value {
    json!({ "source_kind": item.source_kind, "source_id": item.source_id, "item_key": item.key })
}

/// The labels of the `adopted` resource `item` becomes: where it runs, as its place is named (or
/// by the place's id), for the resource's page (the resource model's system label).
fn adopted_labels(item: &Chosen, places: &Places) -> Labels {
    let place = places
        .get(&(item.source_kind.clone(), item.source_id.clone()))
        .unwrap_or(&item.source_id);
    std::iter::once((RUNS_ON.to_owned(), label_value(place))).collect()
}

/// What the resource model would refuse of the chosen items' resources, asked before anything
/// is made: each spec against the `adopted` kind's schema, and each one's labels.
fn preflight(deps: &Deps, chosen: &[Chosen], places: &Places) -> Result<(), OneError> {
    for item in chosen {
        if let Some(problems) = deps
            .resource_kinds
            .validate(crate::ADOPTED_KIND, &adopted_spec(item))
            && !problems.is_empty()
        {
            let list: Vec<String> = problems
                .iter()
                .map(|p| format!("{}: {}", p.pointer, p.message))
                .collect();
            return Err(errors::invalid(&format!(
                "{} cannot be a resource: {}",
                item.key,
                list.join("; ")
            )));
        }
        labels::check(&adopted_labels(item, places))
            .map_err(|why| errors::invalid(&format!("{}: {why}", item.key)))?;
    }
    Ok(())
}

/// What one adoption request records.
struct Request<'a> {
    /// The chosen items, as the first look read them.
    chosen: &'a [Chosen],
    input: &'a AdoptInput,
    home: Option<&'a Home>,
    places: &'a Places,
    by: &'a str,
    /// The digest of the plans the first look made: the last step's must be the same.
    digest: &'a str,
}

/// Refuses the request when any chosen item cannot be adopted, naming each and why.
fn refuse_any(refused: &[Value]) -> Result<(), OneError> {
    if refused.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = refused
        .iter()
        .map(|r| {
            format!(
                "{} ({})",
                r["item"].as_str().unwrap_or_default(),
                r["reason"].as_str().unwrap_or_default()
            )
        })
        .collect();
    Err(errors::refuse(
        Reason::AdoptionRefused,
        &format!("cannot adopt {}", list.join(", ")),
    ))
}

/// Makes each chosen item's resource (decision 22) through the resource model, each in its own
/// transaction, while `guard` (the adoption's transaction) holds only the places' locks; the
/// deadline is checked before each one. Whether the person may make them is asked once, not once
/// per item. `made` collects `(item id, resource id)`, for
/// [`record`] and [`unmake`]. Without a home (no resource model), nothing is made.
async fn make(
    deps: &Deps,
    cx: &ActionContext,
    guard: &mut sqlx::PgConnection,
    request: &Request<'_>,
    made: &mut Vec<(String, String)>,
) -> Result<(), OneError> {
    let Some(home) = request.home else {
        return Ok(());
    };
    let maker = deps
        .resources
        .owned_maker(owned_by(cx), crate::ADOPTED_KIND)
        .await?;
    for item in request.chosen {
        in_time(deps, guard).await?;
        let name = request.input.names.get(&item.id).unwrap_or(&item.name);
        let created = maker
            .create(
                OwnedResource::new(
                    owned_by(cx),
                    home.project_id.clone(),
                    home.environment.clone(),
                    crate::ADOPTED_KIND,
                    name.clone(),
                    adopted_spec(item),
                )
                .with_labels(adopted_labels(item, request.places)),
            )
            .await?;
        made.push((item.id.clone(), created.id));
    }
    Ok(())
}

/// The adoption's short last step, in its transaction: asks whether its person may still adopt
/// and whether the project and environment the resources were made in are still there, locks the
/// chosen items, checks their plan again (it must be the one the first look made), and records
/// each adoption with the resource [`make`] made for it, announced, with one audit entry for the
/// request; then checks the deadline once more.
///
/// The two questions come before the row locks: each takes
/// a connection of its own from the pool, and until its first row lock the transaction has no id,
/// so however long they wait for one, no durable consumer is held back.
async fn record(
    deps: &Deps,
    cx: &ActionContext,
    tx: &mut sqlx::PgConnection,
    request: &Request<'_>,
    made: &[(String, String)],
) -> Result<Vec<Value>, OneError> {
    let workspace = cx.workspace;
    still_may_adopt(deps, cx).await?;
    if let Some(home) = request.home {
        home_still_there(deps, workspace, home).await?;
    }
    // Locked for the transaction: two adoptions of one item cannot both be recorded. The first
    // row lock gives the transaction its id.
    let chosen = chosen(tx, workspace, &request.input.items, true).await?;
    let offers = offers_of(tx, workspace, &chosen).await?;
    let (plans, refused, digest) = plans(deps, &chosen, &offers);
    refuse_any(&refused)?;
    if digest != request.digest {
        return Err(errors::refuse(
            Reason::PlanChanged,
            "the items changed while the adoption was being made: plan again",
        ));
    }
    let mut views = Vec::new();
    for (item, plan) in chosen.iter().zip(&plans) {
        let name = request.input.names.get(&item.id).unwrap_or(&item.name);
        let resource = made
            .iter()
            .find(|(id, _)| *id == item.id)
            .map(|(_, resource)| resource.clone());
        if request.home.is_some() && resource.is_none() {
            return Err(OneError::internal(format!(
                "no resource was made for {}",
                item.key
            )));
        }
        let row = NewAdoption {
            item,
            plan,
            name,
            project: request
                .home
                .map(|h| h.project_slug.clone())
                .or_else(|| request.input.project.clone()),
            environment: request
                .home
                .map(|h| h.environment.clone())
                .or_else(|| request.input.environment.clone()),
            resource,
            by: request.by,
        };
        views.push(insert(tx, &deps.sources, workspace, &row).await?);
    }
    // One notice per place of the call, naming how many it adopted there: the other events are
    // quiet.
    for event in store::adoption_events(&views, workspace) {
        store::announce(tx, workspace, "discovery.adopted", event).await?;
    }
    let adopted: Vec<&Value> = views.iter().map(|v| &v["id"]).collect();
    let resources: Vec<&Value> = views.iter().map(|v| &v["resource"]).collect();
    let keys: Vec<&str> = chosen.iter().map(|c| c.key.as_str()).collect();
    store::audit(
        tx,
        &cx.principal,
        workspace,
        "discovery.adopt",
        views
            .first()
            .and_then(|v| v["id"].as_str())
            .unwrap_or_default(),
        json!({ "adoptions": adopted, "resources": resources, "items": keys, "effect": "none" }),
    )
    .await?;
    in_time(deps, tx).await?;
    Ok(views)
}

/// The permission an adoption needs (the `discovery.adopt` action's).
const ADOPT_PERMISSION: &str = "discovery:adopt";

/// Whether the person who asked may still adopt in the adoption's workspace, asked again in its
/// last step: the making asks once, so someone removed from
/// the team, or whose role lost `discovery:adopt`, while the resources were made records nothing,
/// and what was made is removed again. The platform itself is not asked.
async fn still_may_adopt(deps: &Deps, cx: &ActionContext) -> Result<(), OneError> {
    if matches!(cx.principal, Principal::System) {
        return Ok(());
    }
    match deps
        .tenancy
        .effective_permissions(&cx.principal, cx.workspace)
        .await?
    {
        None => Err(OneError::forbidden(
            "not-a-member: who asked is no longer a member of this team; nothing was adopted",
        )),
        Some(granted) if !granted.contains(ADOPT_PERMISSION) => Err(OneError::forbidden(format!(
            "your role no longer includes `{ADOPT_PERMISSION}`; nothing was adopted"
        ))),
        Some(_) => Ok(()),
    }
}

/// Whether the project and the environment the adoption's resources were made in are still
/// there, asked again in its last step: a project that holds
/// resources is no longer deleted (spec 022 / H01, Q-H01-9), but one can still go another way
/// (removed before that rule, or from the database by hand), so one gone while the resources were
/// made refuses the adoption with its own reason, `project_gone` (not
/// `plan_changed`, since planning again would not help), and what was made is removed again. A
/// custom environment that holds resources
/// cannot be deleted, so the resources made keep theirs; it is asked all the same. A built-in
/// environment cannot be deleted at all.
async fn home_still_there(
    deps: &Deps,
    workspace: WorkspaceId,
    home: &Home,
) -> Result<(), OneError> {
    let gone = || {
        errors::refuse(
            Reason::ProjectGone,
            &format!(
                "the project `{}` or its environment `{}` was deleted while the adoption was \
                 being made; nothing was adopted: choose where the resources go and adopt again",
                home.project_slug, home.environment
            ),
        )
    };
    match deps.projects.by_id(&home.project_id).await {
        Ok(project) if project.workspace == workspace => {}
        Ok(_) | Err(OneError::NotFound(_)) => return Err(gone()),
        Err(e) => return Err(e),
    }
    if BUILT_IN_ENVIRONMENTS.contains(&home.environment.as_str()) {
        return Ok(());
    }
    match deps
        .catalog
        .environment_named(workspace, &home.project_id, &home.environment)
        .await
    {
        Ok(Some(_)) | Err(OneError::NotConfigured(_)) => Ok(()),
        Ok(None) => Err(gone()),
        Err(e) => Err(e),
    }
}

/// How long a source may take to name its places for an adoption's resources.
const PLACE_NAMES_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The names of the places of `chosen`, as their sources list them, by `(source kind, place
/// id)`. A source that cannot list them now (or in time) names none: its places are then named
/// by their ids.
async fn place_names(deps: &Deps, workspace: WorkspaceId, chosen: &[Chosen]) -> Places {
    let mut out = BTreeMap::new();
    let kinds: std::collections::BTreeSet<&str> =
        chosen.iter().map(|c| c.source_kind.as_str()).collect();
    for kind in kinds {
        let Some(source) = deps.sources.get(kind) else {
            continue;
        };
        if let Ok(Ok(places)) =
            tokio::time::timeout(PLACE_NAMES_TIMEOUT, source.list(workspace)).await
        {
            for place in places {
                out.insert((place.kind, place.id), place.name);
            }
        }
    }
    out
}

/// A label value made of a place's name: no control character and no bidirectional control (it
/// would reorder the text shown after it), at most 63 characters.
fn label_value(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !is_bidi_control(*c))
        .take(63)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Who asks the resource model about `adopted` resources: this plugin, for the principal, in the
/// workspace.
fn owned_by(cx: &ActionContext) -> OwnedBy {
    OwnedBy::new(crate::PLUGIN, cx.workspace, cx.principal.clone())
}

/// Removes the resources an adoption request made before it failed, best effort (a resource
/// left behind is logged, and the orphan sweep removes it later). As the platform, which the
/// resource model allows for removal only: the person may no
/// longer be a member, and the model would refuse their removal.
async fn unmake(deps: &Deps, cx: &ActionContext, made: &[(String, String)]) {
    let by = OwnedBy::new(crate::PLUGIN, cx.workspace, Principal::System);
    for (_, id) in made {
        if let Err(e) = deps
            .resources
            .remove_owned(&by, crate::ADOPTED_KIND, id)
            .await
        {
            tracing::warn!(resource = %id, error = %e, "discovery: a resource made for an adoption that failed was not removed");
        }
    }
}

/// The places of newly adopted items, each with its first new adoption as the plan of the map
/// it is handed: `(source kind, place id, plan)`.
fn places_of(chosen: &[Chosen], views: &[Value]) -> Vec<(String, String, String)> {
    chosen
        .iter()
        .zip(views)
        .map(|(item, view)| {
            (
                item.source_kind.clone(),
                item.source_id.clone(),
                view["id"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

/// One adoption row to record.
struct NewAdoption<'a> {
    item: &'a Chosen,
    plan: &'a Value,
    name: &'a str,
    /// The project's slug and the environment's name it went to (what was asked for, when no
    /// resource was made).
    project: Option<String>,
    environment: Option<String>,
    /// The `adopted` resource it became (decision 22); `None` without a resource model.
    resource: Option<String>,
    by: &'a str,
}

/// Every verb the plan could offer: the verbs it offers now, and the ones its place does not offer
/// now (`not_offered`), in [`Verb::ALL`]'s order. What the adoption answers to now follows its
/// place ([`store::offered`]).
fn potential_verbs(plan: &Value) -> Vec<String> {
    let offered = plan["verbs"].as_array().into_iter().flatten();
    let not_offered = plan["missing"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["why"] == "not_offered")
        .map(|m| &m["verb"]);
    let named: Vec<&str> = offered
        .chain(not_offered)
        .filter_map(Value::as_str)
        .collect();
    Verb::ALL
        .iter()
        .filter(|verb| named.contains(&verb.as_str()))
        .map(|verb| verb.as_str().to_owned())
        .collect()
}

/// Records the adoption of `row.item` as its plan says, in the caller's transaction.
async fn insert(
    tx: &mut sqlx::PgConnection,
    sources: &Sources,
    workspace: WorkspaceId,
    row: &NewAdoption<'_>,
) -> Result<Value, OneError> {
    let item = row.item;
    let verbs = potential_verbs(row.plan);
    let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO p_discovery.adoptions
             (id, workspace_id, item_id, source_kind, source_id, item_key, name, project,
              environment, verbs, effect, includes, adopted_by, resource)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'none', $11, $12, $13)
         RETURNING {}",
        store::ADOPTION_COLUMNS
    )))
    .bind(ids::adoption())
    .bind(workspace.to_string())
    .bind(&item.id)
    .bind(&item.source_kind)
    .bind(&item.source_id)
    .bind(&item.key)
    .bind(row.name)
    .bind(&row.project)
    .bind(&row.environment)
    .bind(&verbs)
    .bind(&item.includes)
    .bind(row.by)
    .bind(&row.resource)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => errors::refuse(
            Reason::AdoptionRefused,
            &format!("cannot adopt {} (already_adopted)", item.key),
        ),
        _ => pg(e),
    })?;
    store::adoption_view(&inserted, sources).map_err(pg)
}

/// `discovery.release`: ends an adoption; the record stays as history and nothing at the place
/// changes.
pub(crate) async fn release(
    deps: &Deps,
    cx: &ActionContext,
    adoption: &str,
) -> Result<Value, OneError> {
    if !ids::valid(adoption, ids::ADOPTION) {
        return Err(OneError::not_found(format!("adoption `{adoption}`")));
    }
    let by = cx
        .principal
        .account()
        .map_or_else(|| "system".to_owned(), |a| a.to_string());
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {}, released_at IS NOT NULL AS released FROM p_discovery.adoptions
          WHERE id = $1 AND workspace_id = $2 FOR UPDATE",
        store::ADOPTION_COLUMNS
    )))
    .bind(adoption)
    .bind(cx.workspace.to_string())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg)?
    .ok_or_else(|| OneError::not_found(format!("adoption `{adoption}`")))?;
    if row.try_get::<bool, _>("released").map_err(pg)? {
        return Err(errors::refuse(
            Reason::AlreadyReleased,
            "this adoption was released already",
        ));
    }
    // The resource goes first (decision 25; nothing at the place changes), while the adoption is
    // locked: if it cannot go, the adoption stays in force as it was. Removing one that is gone
    // already is not an error, so asking again finishes a release cut short. Without the
    // resource model in this build the resource stays, standing for nothing.
    if let Some(resource) = row.try_get::<Option<String>, _>("resource").map_err(pg)? {
        match deps
            .resources
            .remove_owned(&owned_by(cx), crate::ADOPTED_KIND, &resource)
            .await
        {
            Ok(()) | Err(OneError::NotConfigured(_)) => {}
            Err(e) => return Err(e),
        }
    }
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE p_discovery.adoptions SET released_at = now(), released_by = $3
          WHERE id = $1 AND workspace_id = $2 RETURNING {}",
        store::ADOPTION_COLUMNS
    )))
    .bind(adoption)
    .bind(cx.workspace.to_string())
    .bind(&by)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;
    let view = store::adoption_view(&row, &deps.sources).map_err(pg)?;
    store::announce(
        &mut tx,
        cx.workspace,
        "discovery.released",
        store::adoption_event(&view, cx.workspace),
    )
    .await?;
    store::audit(
        &mut tx,
        &cx.principal,
        cx.workspace,
        "discovery.release",
        adoption,
        json!({ "item": view["key"], "source_kind": view["source_kind"],
                "source_id": view["source_id"], "resource": view["resource"], "effect": "none" }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    // The place's map no longer names it: from now on the place refuses to act on it.
    let place = (
        view["source_kind"].as_str().unwrap_or_default().to_owned(),
        view["source_id"].as_str().unwrap_or_default().to_owned(),
        adoption.to_owned(),
    );
    crate::act::resync_later(deps, cx.workspace, vec![place], Some(by));
    Ok(view)
}

#[cfg(test)]
mod tests {
    use ever_one_discovery_api::kinds::BUILTIN;
    use ever_one_discovery_api::{Effect, ItemKinds, Verb};
    use serde_json::Value;

    use super::{Chosen, Refusal, label_value, plan_one, potential_verbs};

    /// A place's name becomes the `ever.runs-on` label shown on the
    /// resource's page, so a bidirectional control (U+202A–202E, U+2066–2069) is dropped like a
    /// control character, not kept to reorder what is shown after it.
    #[test]
    fn a_label_made_of_a_place_name_keeps_no_bidirectional_control() {
        // Control: a plain name, and letters of a right-to-left script, stay as they are.
        assert_eq!(label_value("Shop box"), "Shop box");
        assert_eq!(label_value("שרת"), "שרת");
        for c in ('\u{202A}'..='\u{202E}').chain('\u{2066}'..='\u{2069}') {
            let named = format!("Shop{c} box{c}");
            assert_eq!(label_value(&named), "Shop box", "U+{:04X}", u32::from(c));
        }
        // Neighbours of the ranges are not controls of that kind, and stay.
        assert_eq!(label_value("a\u{2029}b"), "a\u{2029}b");
        assert_eq!(label_value("a\u{206A}b"), "a\u{206A}b");
        // Control characters go too; the value keeps at most 63 characters, trimmed.
        assert_eq!(label_value(" a\tb\u{7}c "), "abc");
        assert_eq!(label_value(&"x".repeat(80)).chars().count(), 63);
    }

    fn chosen(kind: &str) -> Chosen {
        Chosen {
            id: "dsi_x".into(),
            source_kind: "fixture".into(),
            source_id: "p".into(),
            key: format!("{kind}:shop"),
            kind: kind.into(),
            name: "shop".into(),
            managed: false,
            class: None,
            gone: false,
            adopted: false,
            notes: vec![("backup.unknown".into(), Value::Null)],
            includes: vec!["container:shop-web-1".into()],
        }
    }

    #[test]
    fn a_plan_offers_the_kinds_verbs_the_source_can_do_and_changes_nothing() {
        let kinds = ItemKinds::new();
        let can = [Verb::Status, Verb::Logs, Verb::Restart, Verb::Backup];
        let planned = plan_one(&chosen("stack"), kinds.get("stack"), Some(&can), None).unwrap();
        assert_eq!(planned.plan.effect, Effect::None);
        assert_eq!(
            planned.plan.verbs,
            vec![Verb::Status, Verb::Logs, Verb::Restart],
            "a stack has no backup verb, and the source cannot start or stop"
        );
        let missing: Vec<_> = planned.missing.iter().map(|m| (m.verb, m.why)).collect();
        assert_eq!(
            missing,
            vec![
                (Verb::Start, "source_cannot"),
                (Verb::Stop, "source_cannot")
            ]
        );
        assert_eq!(planned.plan.includes, vec!["container:shop-web-1"]);
        assert_eq!(planned.plan.notes, vec!["backup.unknown"]);
        // Without the source's plugin, nothing can be carried out.
        let off = plan_one(&chosen("stack"), kinds.get("stack"), None, None).unwrap();
        assert_eq!(off.plan.verbs, [] as [ever_one_discovery_api::Verb; 0]);
        assert!(off.missing.iter().all(|m| m.why == "source_unavailable"));
    }

    #[test]
    fn an_observe_only_item_answers_to_status_and_the_plan_says_why_not_more() {
        let kinds = ItemKinds::new();
        let mut process = chosen("process");
        process.notes = vec![("manager.observe_only".into(), Value::Null)];
        let mut unit = chosen("unit");
        unit.notes = vec![("manager.observe_only".into(), Value::Null)];
        let all = Verb::ALL;
        let planned = plan_one(&unit, kinds.get("unit"), Some(all), None).unwrap();
        assert_eq!(planned.plan.verbs, vec![Verb::Status]);
        assert!(
            planned
                .missing
                .iter()
                .all(|m| m.why == "observe_only" && m.verb != Verb::Status)
        );
        assert_eq!(planned.missing.len(), 5);
        // Control: the same unit without the note answers to every verb of its kind.
        let free = plan_one(&chosen("unit"), kinds.get("unit"), Some(all), None).unwrap();
        assert_eq!(free.plan.verbs.len(), 6);
        assert_eq!(free.missing, [] as [crate::adopt::Missing; 0]);
        assert!(plan_one(&process, kinds.get("process"), Some(all), None).is_ok());
    }

    /// Decision 24: an observe-only item adopted while its place offers reading only records no
    /// verb but `status`, so it never answers to `restart` once the place's owner allows control.
    #[test]
    fn an_observe_only_item_records_no_verb_its_place_may_offer_later() {
        let kinds = ItemKinds::new();
        let mut unit = chosen("unit");
        unit.notes = vec![("manager.observe_only".into(), Value::Null)];
        let read = [Verb::Status, Verb::Logs];
        let recorded = |planned: &super::Planned| {
            let mut view = serde_json::to_value(&planned.plan).unwrap();
            view["missing"] = planned
                .missing
                .iter()
                .map(|m| serde_json::json!({ "verb": m.verb.as_str(), "why": m.why }))
                .collect();
            potential_verbs(&view)
        };
        let planned = plan_one(&unit, kinds.get("unit"), Some(Verb::ALL), Some(&read)).unwrap();
        assert_eq!(planned.plan.verbs, vec![Verb::Status]);
        assert!(
            planned.missing.iter().all(|m| m.why == "observe_only"),
            "{:?}",
            planned.missing
        );
        assert_eq!(recorded(&planned), vec!["status"]);
        // Control: the same unit without the note records what its place may offer later.
        let free = plan_one(
            &chosen("unit"),
            kinds.get("unit"),
            Some(Verb::ALL),
            Some(&read),
        )
        .unwrap();
        assert_eq!(free.plan.verbs, vec![Verb::Status, Verb::Logs]);
        assert_eq!(
            recorded(&free),
            vec!["status", "logs", "start", "stop", "restart", "reload"]
        );
    }

    #[test]
    fn what_cannot_be_adopted_is_refused_with_its_reason() {
        let kinds = ItemKinds::new();
        let all = Some(Verb::ALL);
        assert!(
            plan_one(&chosen("unit"), kinds.get("unit"), all, None).is_ok(),
            "control"
        );
        assert_eq!(
            plan_one(&chosen("listener"), kinds.get("listener"), all, None).unwrap_err(),
            Refusal::NotAdoptable
        );
        assert_eq!(
            plan_one(
                &chosen("k8s.workload"),
                kinds.get("k8s.workload"),
                all,
                None
            )
            .unwrap_err(),
            Refusal::KindUnknown
        );
        let mut gone = chosen("unit");
        gone.gone = true;
        assert_eq!(
            plan_one(&gone, kinds.get("unit"), all, None).unwrap_err(),
            Refusal::Gone
        );
        let mut adopted = chosen("unit");
        adopted.adopted = true;
        assert_eq!(
            plan_one(&adopted, kinds.get("unit"), all, None).unwrap_err(),
            Refusal::AlreadyAdopted
        );
        let mut ours = chosen("container");
        ours.managed = true;
        assert_eq!(
            plan_one(&ours, kinds.get("container"), all, None).unwrap_err(),
            Refusal::Managed
        );
        // What the agent's alias map refuses is refused up front, with the reason: a part of
        // the host itself, a part of the system.
        let mut sshd = chosen("unit");
        sshd.key = "unit:sshd.service".into();
        assert_eq!(
            plan_one(&sshd, kinds.get("unit"), all, None).unwrap_err(),
            Refusal::Protected
        );
        assert_eq!(Refusal::Protected.as_str(), "protected");
        let mut system = chosen("container");
        system.class = Some("system".into());
        assert_eq!(
            plan_one(&system, kinds.get("container"), all, None).unwrap_err(),
            Refusal::PartOfTheSystem
        );
        assert_eq!(Refusal::PartOfTheSystem.as_str(), "part_of_the_system");
        // Control: a container named like a host's service is a person's container.
        let mut named = chosen("container");
        named.key = "container:sshd".into();
        assert!(plan_one(&named, kinds.get("container"), all, None).is_ok());
        // Every built-in kind that is not adoptable is refused, every adoptable one planned.
        for spec in BUILTIN {
            let planned = plan_one(&chosen(spec.id), Some(*spec), all, None);
            assert_eq!(planned.is_ok(), spec.adoptable, "{}", spec.id);
        }
    }

    /// At a place whose verbs are the place's own, the plan offers only what the place says it
    /// carries out now; every other verb of the kind is `not_offered`, and the adoption records
    /// them all, so it follows its place without being adopted again.
    #[test]
    fn a_plan_offers_only_what_the_place_says_it_carries_out() {
        let kinds = ItemKinds::new();
        let can = [
            Verb::Status,
            Verb::Logs,
            Verb::Start,
            Verb::Stop,
            Verb::Restart,
        ];
        // Reading allowed, control not.
        let read = [Verb::Status, Verb::Logs];
        let planned = plan_one(
            &chosen("container"),
            kinds.get("container"),
            Some(&can),
            Some(&read),
        )
        .unwrap();
        assert_eq!(planned.plan.verbs, vec![Verb::Status, Verb::Logs]);
        let missing: Vec<_> = planned.missing.iter().map(|m| (m.verb, m.why)).collect();
        // A container's `exec`, which the source cannot do, stays `source_cannot`.
        assert_eq!(
            missing,
            vec![
                (Verb::Start, "not_offered"),
                (Verb::Stop, "not_offered"),
                (Verb::Restart, "not_offered"),
                (Verb::Exec, "source_cannot"),
            ]
        );
        // Nothing allowed: nothing offered, and every verb the source can do is `not_offered`.
        let off = plan_one(
            &chosen("container"),
            kinds.get("container"),
            Some(&can),
            Some(&[]),
        )
        .unwrap();
        assert_eq!(off.plan.verbs, [] as [ever_one_discovery_api::Verb; 0]);
        let not_offered: Vec<Verb> = off
            .missing
            .iter()
            .filter(|m| m.why == "not_offered")
            .map(|m| m.verb)
            .collect();
        assert_eq!(not_offered, can.to_vec());
        // What the source cannot do stays `source_cannot`, whatever the place offers.
        let unit = plan_one(
            &chosen("unit"),
            kinds.get("unit"),
            Some(&can),
            Some(Verb::ALL),
        )
        .unwrap();
        assert!(unit.missing.iter().any(|m| m.why == "source_cannot"));
        // Control: everything offered, nothing missing of what the source can do.
        let all = plan_one(
            &chosen("container"),
            kinds.get("container"),
            Some(&can),
            Some(&can),
        )
        .unwrap();
        assert_eq!(all.plan.verbs, can.to_vec());
        // The adoption records what is offered and what is not offered now, never what the
        // source cannot do.
        let mut view = serde_json::to_value(&planned.plan).unwrap();
        view["missing"] = serde_json::json!([
            { "verb": "restart", "why": "not_offered" },
            { "verb": "start", "why": "not_offered" },
            { "verb": "stop", "why": "not_offered" },
            { "verb": "reload", "why": "source_cannot" },
        ]);
        assert_eq!(
            potential_verbs(&view),
            vec!["status", "logs", "start", "stop", "restart"]
        );
    }

    /// A team has at most its share of adoptions under way, the
    /// server at most its own, and each is given back when its adoption ends.
    #[test]
    fn adoptions_under_way_are_bounded_per_team_and_in_all() {
        use ever_one_core::WorkspaceId;

        use super::InFlight;
        use crate::errors::{Reason, reason_of};

        let in_flight = InFlight::new(2, 3);
        let (a, b) = (WorkspaceId::new(), WorkspaceId::new());
        let first = in_flight.take(a).unwrap();
        let second = in_flight.take(a).unwrap();
        // The team's third: refused, naming the team.
        let third = in_flight.take(a).err().unwrap();
        assert_eq!(reason_of(&third), Some(Reason::TooManyAdoptions));
        assert!(third.to_string().contains("this team has 2"), "{third}");
        // Another team still has room, until the server is full.
        let other = in_flight.take(b).unwrap();
        let full = in_flight.take(b).err().unwrap();
        assert_eq!(reason_of(&full), Some(Reason::TooManyAdoptions));
        assert!(
            full.to_string()
                .contains("3 adoptions are under way on this server"),
            "{full}"
        );
        // Control: once one of the team's adoptions is over, its next one goes through.
        drop(first);
        let again = in_flight.take(a);
        assert!(again.is_ok(), "{:?}", again.err());
        // And the counts follow the slots: every slot given back, the server is empty again.
        drop((again, second, other));
        let all: Vec<_> = (0..2).map(|_| in_flight.take(a).unwrap()).collect();
        assert_eq!(all.len(), 2);
        assert!(in_flight.take(b).is_ok());
    }

    /// Adoptions at once never take more than a third of the database pool, and always at least
    /// one: each may hold three connections at once, so seven of the default
    /// pool of 20 would want 21.
    #[test]
    fn adoptions_at_once_keep_to_a_third_of_the_pool() {
        use super::{
            ADOPTIONS_AT_ONCE, CONNECTIONS_PER_ADOPTION, MOST_ADOPTIONS_AT_ONCE, adoptions_at_once,
        };

        assert_eq!(CONNECTIONS_PER_ADOPTION, 3);
        assert_eq!(
            adoptions_at_once(ADOPTIONS_AT_ONCE, 20),
            4,
            "the default, with the default pool"
        );
        assert_eq!(adoptions_at_once(7, 20), 6, "seven would want 21 of 20");
        assert_eq!(adoptions_at_once(MOST_ADOPTIONS_AT_ONCE, 20), 6);
        assert_eq!(adoptions_at_once(4, 6), 2);
        assert_eq!(adoptions_at_once(4, 5), 1);
        assert_eq!(adoptions_at_once(4, 3), 1);
        assert_eq!(adoptions_at_once(4, 2), 1);
        assert_eq!(adoptions_at_once(4, 1), 1);
        // Whatever the setting, what the adoptions hold at once fits a pool of three or more.
        for pool in 3..=64 {
            let at_once = u32::try_from(adoptions_at_once(MOST_ADOPTIONS_AT_ONCE, pool)).unwrap();
            assert!(
                at_once * 3 <= pool,
                "{at_once} adoptions in a pool of {pool}"
            );
        }
    }
}
