//! `discovery.scan` (plan §3): ask a source what runs at one of its places, check the answer,
//! and fold it into the stored inventory.
//!
//! Three steps, so that **no transaction is open across the scan** (a transaction with an id
//! holds back every durable consumer while it lives):
//!
//! 1. **claim**, in a short transaction under the place's advisory lock, taken without waiting:
//!    refuse a scan while the place is held (an adoption of it is under way, as its mark says:
//!    409 `adoption_under_way`; else a scan of it runs or is being claimed: `scan_running`), a
//!    second on-demand scan
//!    within the rate window, and any scan while one of the place runs; insert the `scans` row
//!    as `running`. A scheduled scan refused so is left for the next run, and the run goes on
//!    to the next place. The claim also reads the digest of
//!    what is stored for the place, when the stored items are exactly what its last scan carried
//!    ([`store::known_digest`]);
//! 2. **scan**, outside any transaction: the source checks that the place belongs to the
//!    workspace and answers with an inventory, which the platform validates. The request carries
//!    the digest, and a place that found the same answers "unchanged" without the items (spec
//!    080 decision 13);
//! 3. **ingest**, in one transaction: upsert the items, age the missing ones, record the item
//!    events, finish the scan row with the digest of what it stored, append the events to the
//!    outbox and write the audit row. An "unchanged" answer only marks the stored items that are
//!    not gone seen and finishes the scan; when what is stored moved meanwhile, the place is asked
//!    again for its items. Ingest waits for the place at most `scan_lock_wait_seconds` (an
//!    adoption that began after the claim holds it); past that the scan is closed as failed with
//!    `adoption_under_way`, and nothing of its answer is stored.
//!
//! A scan asked twice still ends before it counts as abandoned: an ask of the
//! place takes at most [`SOURCE_TIMEOUT`], and no longer than leaves the wait for the place and
//! [`INGEST_ROOM`] before [`ABANDONED_AFTER`] ([`ask_within`]).
//!
//! The three steps run in a task of their own that the request waits for: a request that goes
//! away (a client that disconnects, an MCP call that is cancelled) never leaves a scan
//! `running`; a scan whose process died is closed by the next scheduled sweep.
//!
//! A source that answers "no such place" to a person leaves no scan behind (the claim is
//! withdrawn): a place of another workspace is a plain 404, and that workspace's scans never
//! name it. To the schedule it leaves a failed scan (`not_found`), so a place that vanished is
//! not asked again every minute ([`crate::sweep`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::Duration;

use ever_one_core::{OneError, Principal, WorkspaceId};
use ever_one_discovery_api::inventory::{InventoryError, Item, Note};
use ever_one_discovery_api::{Inventory, ScanRequest, SourceError, State};
use serde_json::{Value, json};
use sqlx::Row;

use crate::compare::{self, Aging, Facts, Seen, Stored};
use crate::errors::{self, Reason};
use crate::noted::{self, ItemNotes, Noted};
use crate::store::{self, pg};
use crate::{Deps, ids};
use asking::Asks;

/// A scan that ran longer than this is taken as abandoned (its process died): it no longer
/// blocks another, and the next scheduled sweep marks it failed.
pub(crate) const ABANDONED_AFTER: Duration = Duration::from_mins(5);

/// The longest the platform waits for a source's answer.
pub(crate) const SOURCE_TIMEOUT: Duration = Duration::from_mins(2);

/// How long a scan's answer waits for its place by default (the setting
/// `scan_lock_wait_seconds`): an adoption's last step takes a moment; an adoption that began
/// after the scan was claimed holds the place until it ends, minutes for a large one.
pub(crate) const SCAN_LOCK_WAIT: Duration = Duration::from_secs(10);

/// The longest a scan's answer may be set to wait for its place.
pub(crate) const LONGEST_SCAN_LOCK_WAIT: Duration = Duration::from_mins(1);

/// The reason a scheduled scan of a place its source no longer has is recorded with.
pub(crate) const NOT_FOUND: &str = "not_found";

/// What a scan keeps, after it last asks its place, for its own last steps: the writes of an
/// ingest (the wait for the place comes on top).
pub(crate) const INGEST_ROOM: Duration = Duration::from_secs(30);

/// How long an ask of the place may take when it starts `since` the claim: the source's own
/// limit ([`SOURCE_TIMEOUT`]), cut so that the ask, a wait of `lock_wait` for the place and
/// [`INGEST_ROOM`] end before the scan counts as abandoned ([`ABANDONED_AFTER`]). The first ask is
/// never cut (two minutes, a minute's wait and the room fit in five); an ask after an "unchanged"
/// that no longer holds may be. An ask with no time left times out at once, and the scan is
/// closed as failed: the place did not answer in time.
pub(crate) fn ask_within(since: Duration, lock_wait: Duration) -> Duration {
    ABANDONED_AFTER
        .saturating_sub(since)
        .saturating_sub(lock_wait)
        .saturating_sub(INGEST_ROOM)
        .min(SOURCE_TIMEOUT)
}

/// Statements carry at most this many items (plan §3: a 5,000-item inventory is ten round trips).
const BATCH: usize = 500;

/// At most this many `discovery.item.*` events per scan go to the outbox (each is a round trip
/// of its own); the rest are in `item_events`, and `discovery.scan.finished` says how many were
/// left out, and tells the changes among them that would have told someone ([`telling`]). What
/// tells can fill it only with `gone`, `back` and the `noted` no crowd quiets (critical, or with a
/// stage): a scan's `found`, `changed` and other warning `noted` events crowd long before
/// ([`CROWD`]). The outbox takes
/// `noted` first, and a scan writes at most [`noted::NOTED_CAP`] of them, so every one reaches it
/// (crowded or not, a workflow sees each). Past it, a `back` the summary tells resolves no `gone`
/// (a known limit).
pub(crate) const EVENT_CAP: usize = 200;

/// Above this many `found`, `changed` and warning `noted` events without a stage, counted
/// together, that would each tell someone, a scan tells none of them one by one and its
/// `discovery.scan.finished` tells how many there were instead: about one screen
/// of an inbox. A deploy of one app (its stack, a few containers, their images) stays well under
/// it; a fleet-wide image bump, a rollout or a drained node goes over, and then one notice names
/// the count and links to the place. That notice covers the item events it counts, so a rule that
/// names `discovery.item.found` or `.noted` still hears of the crowd. `gone`, `back`, a critical
/// `noted` and one with a stage (a certificate's appearance) tell one by one up to the cap: a rule
/// may name them alone, and a `back` resolves its `gone`.
pub(crate) const CROWD: usize = 20;

// A crowd is decided below the cap: a calm scan's `found` and
// `changed` events would fit in the outbox on their own.
const _: () = assert!(CROWD < EVENT_CAP);

// Every `noted` a scan writes reaches the outbox, which takes them first, and leaves room beside
// them for what went and came back.
const _: () = assert!(noted::NOTED_CAP < EVENT_CAP);

/// Who asked for a scan.
#[derive(Debug, Clone)]
pub(crate) enum Requester {
    /// A person (or their key, or their assistant), on demand: the rate window applies.
    Person(Principal),
    /// The scheduled sweep.
    Schedule,
    /// The place came online for the first time (a server's agent linked: decision 13).
    Connect,
    /// What runs at the place changed, as its source said (a server's agent saw its
    /// engine change); at most one per window ([`crate::changes`]).
    Change,
}

impl Requester {
    fn principal(&self) -> Principal {
        match self {
            Self::Person(p) => p.clone(),
            Self::Schedule | Self::Connect | Self::Change => Principal::System,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Person(p) => p
                .account()
                .map_or_else(|| "system".to_owned(), |a| a.to_string()),
            Self::Schedule => "schedule".to_owned(),
            Self::Connect => "connect".to_owned(),
            Self::Change => "change".to_owned(),
        }
    }
}

/// Checks a place id a person typed before it reaches a source: 1 to 200 printable characters.
pub(crate) fn check_source_id(id: &str) -> Result<(), OneError> {
    if id.is_empty() || id.len() > 200 || id.chars().any(char::is_control) {
        return Err(errors::invalid(
            "source_id is 1 to 200 printable characters",
        ));
    }
    Ok(())
}

/// Scans the place `source_id` of kind `source_kind` for `workspace` and answers the scan.
///
/// # Errors
/// Not found (no such source kind or place), too many (the rate window), a conflict (a scan
/// of the place runs), the source's refusal, an inventory out of bounds, storage failures.
pub(crate) async fn run(
    deps: &Deps,
    workspace: WorkspaceId,
    requester: &Requester,
    source_kind: &str,
    source_id: &str,
) -> Result<Value, OneError> {
    check_source_id(source_id)?;
    // A task of its own: dropping the caller (a disconnect, a cancelled call) does not cancel
    // the scan between its claim and its end, so its row never stays `running`.
    let (deps, requester) = (deps.clone(), requester.clone());
    let (kind, id) = (source_kind.to_owned(), source_id.to_owned());
    tokio::spawn(async move { run_here(&deps, workspace, &requester, &kind, &id).await })
        .await
        .map_err(|e| OneError::internal(format!("the scan task stopped: {e}")))?
}

/// [`run`], in the caller's task.
async fn run_here(
    deps: &Deps,
    workspace: WorkspaceId,
    requester: &Requester,
    source_kind: &str,
    source_id: &str,
) -> Result<Value, OneError> {
    let source = deps
        .sources
        .get(source_kind)
        .ok_or_else(|| OneError::not_found(format!("source kind `{source_kind}`")))?;
    let window = match requester {
        Requester::Person(_) => Some(deps.settings.on_demand_interval_seconds),
        Requester::Schedule | Requester::Connect | Requester::Change => None,
    };
    let (scan_id, known) =
        claim(deps, workspace, requester, source_kind, source_id, window).await?;
    let place = Place {
        deps,
        workspace,
        requester,
        scan_id: &scan_id,
        kind: source_kind,
        id: source_id,
        asks: Asks::new(
            source.as_ref(),
            workspace,
            source_id,
            deps.settings.scan_lock_wait(),
        ),
    };

    let inventory = place.answer(known.as_deref()).await?;
    let stored = match known.as_deref().filter(|_| inventory.unchanged) {
        None => {
            ingest(
                deps,
                workspace,
                requester,
                &scan_id,
                source_kind,
                source_id,
                &inventory,
            )
            .await
        }
        Some(known) => match ingest_unchanged(&place, &inventory, known).await {
            Ok(Some(view)) => Ok(view),
            // What the place was told it holds is not what is stored now: ask for the items.
            Ok(None) => {
                let inventory = place.answer(None).await?;
                ingest(
                    deps,
                    workspace,
                    requester,
                    &scan_id,
                    source_kind,
                    source_id,
                    &inventory,
                )
                .await
            }
            Err(e) => Err(e),
        },
    };
    match stored {
        Ok(view) => Ok(view),
        Err(e) => {
            // Close the scan, so it does not block the next one until it counts as abandoned.
            let (reason, detail) = if errors::reason_of(&e) == Some(Reason::AdoptionUnderWay) {
                (
                    Reason::AdoptionUnderWay.as_str(),
                    "the place was being adopted when the answer came; nothing was stored",
                )
            } else {
                ("ingest_failed", "the scan's answer could not be stored")
            };
            if let Err(also) = fail(deps, workspace, requester, &scan_id, reason, detail).await {
                tracing::warn!(error = %also, "discovery: a failed ingest could not be recorded");
            }
            Err(e)
        }
    }
}

/// How a scan asks its place: the source is not a field of [`Place`], and the one in its `Asks` is
/// private to this module, so [`Place::answer`] cannot reach it past [`Asks::ask`], whose every ask
/// ends in the time its scan has left. The pin is that field only: `Place` still holds `Deps`, and
/// the compiler does not keep it from asking a source found there.
mod asking {
    use std::time::Duration;

    use ever_one_core::WorkspaceId;
    use ever_one_discovery_api::{DiscoverySource, Inventory, ScanRequest, SourceError};

    use super::ask_within;

    /// How a scan claimed now asks its place `id` of `workspace`, whose answer may wait
    /// `lock_wait` for the place.
    pub(super) struct Asks<'a> {
        source: &'a dyn DiscoverySource,
        workspace: WorkspaceId,
        id: &'a str,
        /// When the scan was claimed: its asks end in time ([`ask_within`]).
        claimed: tokio::time::Instant,
        lock_wait: Duration,
    }

    impl<'a> Asks<'a> {
        /// The asks of a scan claimed now.
        pub(super) fn new(
            source: &'a dyn DiscoverySource,
            workspace: WorkspaceId,
            id: &'a str,
            lock_wait: Duration,
        ) -> Self {
            Self {
                source,
                workspace,
                id,
                claimed: tokio::time::Instant::now(),
                lock_wait,
            }
        }

        /// Asks the place: the ask ends in the time [`ask_within`] leaves, and a source that does
        /// not answer by then is offline.
        pub(super) async fn ask(&self, request: &ScanRequest) -> Result<Inventory, SourceError> {
            let within = ask_within(self.claimed.elapsed(), self.lock_wait);
            tokio::time::timeout(within, self.source.scan(self.workspace, self.id, request))
                .await
                .unwrap_or_else(|_| {
                    Err(SourceError::Offline(
                        "the source did not answer in time".into(),
                    ))
                })
        }
    }
}

/// One claimed scan of one place, while it asks the place and stores the answer.
struct Place<'a> {
    deps: &'a Deps,
    workspace: WorkspaceId,
    requester: &'a Requester,
    scan_id: &'a str,
    kind: &'a str,
    id: &'a str,
    /// How it asks the place, in time ([`Asks::ask`]).
    asks: Asks<'a>,
}

impl Place<'_> {
    /// Step 2: asks the place (with `known`, the digest of what is stored, when there is one)
    /// and checks its answer. Every way out but a valid inventory closes the scan.
    async fn answer(&self, known: Option<&str>) -> Result<Inventory, OneError> {
        let Self {
            deps,
            workspace,
            requester,
            scan_id,
            kind: source_kind,
            id: source_id,
            ref asks,
        } = *self;
        let request = ScanRequest {
            known: known.map(str::to_owned),
            ..ScanRequest::default()
        };
        let answer = asks.ask(&request).await;
        let inventory = match answer {
            Ok(inventory) => inventory,
            Err(SourceError::NotFound) => {
                match requester {
                    // A place that is not there leaves nothing behind for a person, nor for the
                    // scan at first link or after a change (its server went meanwhile).
                    Requester::Person(_) | Requester::Connect | Requester::Change => {
                        withdraw(deps, scan_id).await?;
                    }
                    Requester::Schedule => {
                        fail(
                            deps,
                            workspace,
                            requester,
                            scan_id,
                            NOT_FOUND,
                            "the source has no such place now",
                        )
                        .await?;
                    }
                }
                return Err(OneError::not_found(format!(
                    "source `{source_kind}:{source_id}`"
                )));
            }
            Err(e) => {
                let (reason, detail) = errors::source_reason(&e);
                fail(
                    deps,
                    workspace,
                    requester,
                    scan_id,
                    reason.as_str(),
                    &detail,
                )
                .await?;
                return Err(errors::from_source(&e));
            }
        };
        let (reason, detail) = match inventory.validate() {
            // "Unchanged" answers a digest: to a scan that named none, it says nothing.
            Ok(inventory) if inventory.unchanged && known.is_none() => (
                Reason::InventoryInvalid,
                "the place answered \"unchanged\" to a scan that named nothing it holds".to_owned(),
            ),
            Ok(inventory) => return Ok(inventory),
            Err(e) => match e {
                InventoryError::TooManyItems(_) => (Reason::InventoryTooLarge, e.to_string()),
                _ => (Reason::InventoryInvalid, e.to_string()),
            },
        };
        fail(
            deps,
            workspace,
            requester,
            scan_id,
            reason.as_str(),
            &detail,
        )
        .await?;
        Err(errors::refuse(reason, &detail))
    }
}

/// Step 1: refuses a scan the rules do not allow now, else records it as running. Answers the
/// scan's id and the digest of what is stored for the place, when the place may answer
/// "unchanged" to it ([`store::known_digest`]).
async fn claim(
    deps: &Deps,
    workspace: WorkspaceId,
    requester: &Requester,
    kind: &str,
    id: &str,
    window_seconds: Option<u64>,
) -> Result<(String, Option<String>), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // Never waited for: an adoption holds the place for as long
    // as it takes, and the scheduled run scans one place after another, so a wait here would stop
    // every workspace's scheduled scans behind one adoption.
    // Which holds the place is read from the adoption's mark: a scan being
    // claimed holds it too, for a moment, before its row says it runs.
    if !store::try_lock_source(&mut tx, workspace, kind, id).await? {
        let adopting = store::being_adopted(&mut tx, workspace, kind, id).await?;
        let _ = tx.rollback().await;
        return Err(if adopting {
            errors::refuse(
                Reason::AdoptionUnderWay,
                "an adoption of this place is under way: scan again when it is done",
            )
        } else {
            errors::refuse(
                Reason::ScanRunning,
                "a scan of this place is running or being started",
            )
        });
    }
    if let Some(window) = window_seconds.filter(|w| *w > 0) {
        let recent: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM p_discovery.scans
                 WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3
                   AND started_at > now() - make_interval(secs => $4::double precision))",
        )
        .bind(workspace.to_string())
        .bind(kind)
        .bind(id)
        .bind(i64::try_from(window).unwrap_or(i64::MAX))
        .fetch_one(&mut *tx)
        .await
        .map_err(pg)?;
        if recent {
            return Err(errors::refuse(
                Reason::ScanRateLimited,
                &format!("one scan of a place per {window} s: try again shortly"),
            ));
        }
    }
    if running(&mut tx, workspace, kind, id).await? {
        return Err(errors::refuse(
            Reason::ScanRunning,
            "a scan of this place is running",
        ));
    }
    let scan_id = ids::scan();
    sqlx::query(
        "INSERT INTO p_discovery.scans (id, workspace_id, source_kind, source_id, requested_by)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(&scan_id)
    .bind(workspace.to_string())
    .bind(kind)
    .bind(id)
    .bind(requester.label())
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let known = store::known_digest(&mut tx, workspace, kind, id).await?;
    tx.commit().await.map_err(pg)?;
    Ok((scan_id, known))
}

/// Whether a scan of the place runs now (one older than [`ABANDONED_AFTER`] does not count).
async fn running(
    conn: &mut sqlx::PgConnection,
    workspace: WorkspaceId,
    kind: &str,
    id: &str,
) -> Result<bool, OneError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM p_discovery.scans
             WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3
               AND status = 'running'
               AND started_at > now() - make_interval(secs => $4::double precision))",
    )
    .bind(workspace.to_string())
    .bind(kind)
    .bind(id)
    .bind(i64::try_from(ABANDONED_AFTER.as_secs()).unwrap_or(300))
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)
}

/// Withdraws a claim the source answered with "no such place": nothing was scanned.
async fn withdraw(deps: &Deps, scan_id: &str) -> Result<(), OneError> {
    sqlx::query("DELETE FROM p_discovery.scans WHERE id = $1 AND status = 'running'")
        .bind(scan_id)
        .execute(&deps.pool)
        .await
        .map(|_| ())
        .map_err(pg)
}

/// Finishes a scan that has no inventory: the scan row, its event and the audit row.
async fn fail(
    deps: &Deps,
    workspace: WorkspaceId,
    requester: &Requester,
    scan_id: &str,
    reason: &str,
    detail: &str,
) -> Result<(), OneError> {
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // One line of at most 500 characters, without a control character: a NUL would make the
    // update fail and leave the scan `running`.
    let detail: String = detail
        .chars()
        .filter(|c| !c.is_control())
        .take(500)
        .collect();
    sqlx::query(
        "UPDATE p_discovery.scans
            SET status = 'failed', finished_at = now(), error_reason = $2, error = $3
          WHERE id = $1",
    )
    .bind(scan_id)
    .bind(reason)
    .bind(&detail)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let view = store::scan(&mut tx, workspace, scan_id).await?;
    store::announce(
        &mut tx,
        workspace,
        "discovery.scan.finished",
        store::scan_event(&view, workspace, 0, 0, "info", &[]),
    )
    .await?;
    store::audit(
        &mut tx,
        &requester.principal(),
        workspace,
        "discovery.scan",
        scan_id,
        json!({ "source_kind": view["source_kind"], "source_id": view["source_id"],
                "status": "failed", "reason": reason }),
    )
    .await?;
    tx.commit().await.map_err(pg)
}

/// One item's row, ready for a batch statement.
struct ItemRow<'a> {
    id: String,
    item: &'a Item,
    /// The notes to store, as JSON: the item's own, as [`noted::settle`] left them.
    notes: String,
}

/// One item event, ready for a batch statement and the outbox.
struct Event {
    item_id: String,
    kind: &'static str,
    changed: Vec<String>,
    key: String,
    item_kind: String,
    name: String,
    state: String,
    class: Option<String>,
    /// A key the place never stored, from a probe that had never looked at the place before this
    /// scan (it failed or was skipped on the place's first scan, or it came with an agent
    /// upgrade): it was already there, so it tells nobody, as a first scan does. Only a `found`
    /// event is one ([`is_first_look`]).
    first_look: bool,
    /// A `changed` of the exposure verdict alone that stays quiet ([`quiet_verdict`]).
    quiet_verdict: bool,
    /// What a `noted` event notes (its `changed` names the code).
    noted: Option<Noted>,
}

impl Event {
    /// Whether it is a `noted` that steps a note's stage down: a workflow reads it, nobody is told.
    fn restaged(&self) -> bool {
        self.noted.as_ref().is_some_and(Noted::restaged)
    }

    /// How bad what it tells is, for a summary's worst: `critical` (3) for a critical `noted`,
    /// `warning` (2) for a `gone` or another `noted`, `success` (1) for a `back`, else `info` (0).
    fn worst(&self) -> usize {
        match (self.kind, &self.noted) {
            (_, Some(n)) if n.level == ever_one_discovery_api::Level::Critical => 3,
            ("gone" | "noted", _) => 2,
            ("back", _) => 1,
            _ => 0,
        }
    }
}

/// Whether a `changed` naming the facts `changed` is a change of the exposure verdict alone that
/// stays quiet (spec 080), the verdict going from `before` to `now` (the
/// attribute's text, none when it is absent): recorded in the item's history, told to nobody,
/// outside the crowd, firing no workflow, and put in the outbox after what may tell. The verdict's
/// first appearance (an agent upgrade, a new rule) would otherwise tell a change of every listener
/// and database, so a verdict appearing stays quiet, and so does one that narrows or stays as far
/// from proof as it was (`public` to `unknown`).
///
/// A verdict that leaves proof, from `local`, `private`, `filtered` or `restricted` to anything
/// else (`unknown`, `public`, or none), is told as a change, never kept quiet: a cluster database
/// whose Service becomes a public load balancer changes nothing but this fact. A change of the
/// verdict together with another fact is told too.
///
/// A verdict that leaves proof only because what decides it could not be read this time is
/// quiet too: `unread`, the item carries `exposure.unread` (a
/// cluster's Services list failed, was cut short, or lost a namespace's grant). One failed
/// read would otherwise tell a change of every `private` cluster database, and the next good
/// read turns each back quietly. The verdict itself is `unknown`, so nothing is under-reported;
/// a real change during the failed read goes untold (spec 080 status, Open). Only a verdict
/// that is now `unknown` is quiet so: the note stands for an `unknown` only, and a
/// database that goes `public` beside it tells.
fn quiet_verdict(
    changed: &[String],
    before: Option<&str>,
    now: Option<&str>,
    unread: bool,
) -> bool {
    use ever_one_discovery_api::exposure::{ATTR, Exposure};
    let alone = !changed.is_empty() && changed.iter().all(|fact| fact == ATTR);
    let proven = |verdict: Option<&str>| {
        verdict
            .and_then(Exposure::parse)
            .is_some_and(Exposure::unreachable)
    };
    let leaves_proof = proven(before) && !proven(now);
    let unread = unread && now.and_then(Exposure::parse) == Some(Exposure::Unknown);
    alone && (unread || !leaves_proof)
}

/// Whether a reported item is its probe's first look at the place: a key the place never stored, on
/// a later scan, from a probe that has not looked here before (`looked`). A stored key never is,
/// whatever probe reports it now: a deployment that k8s lists under `….namespaced` after an RBAC
/// change, and that changed, tells. A probe-less item (`""`, from a source that reports no probes)
/// never is: nothing says what reports it, and the place's first scan already keeps what was there
/// quiet.
fn is_first_look(first_scan: bool, seen: Seen, probe: &str, looked: &HashSet<String>) -> bool {
    let looked_before = probe.is_empty() || looked.contains(probe);
    !first_scan && matches!(seen, Seen::Found) && !looked_before
}

/// The order item events go to the outbox in, so the cap leaves out the least telling ones: what
/// may tell someone before a probe's first look and a quiet change of the exposure verdict, and
/// within each, `noted`, then `gone`, then `back`, then `changed`, then `found`, each kind by key:
/// a return of what went tells `back` for the keys the teardown told `gone`, in whatever order the
/// place lists them. `noted` goes first so that every one a scan writes reaches the outbox (at most
/// [`noted::NOTED_CAP`]): a workflow sees each crossing of a certificate's stages.
///
/// A new item's `noted` thus goes out before its own `found`. That is
/// harmless: the router writes each event's notice on its own (only a `back` resolves an earlier
/// `gone`), a workflow trigger reads one event at a time, and a probe's first look notes nothing.
fn outbox_order(events: &[Event]) -> Vec<&Event> {
    let rank = |kind: &str| match kind {
        "noted" => 0,
        "gone" => 1,
        "back" => 2,
        "changed" => 3,
        _ => 4,
    };
    let mut ordered: Vec<&Event> = events.iter().collect();
    ordered.sort_by_cached_key(|e| (e.first_look || e.quiet_verdict, rank(e.kind), e.key.clone()));
    ordered
}

/// What a scan tells (the notes half).
#[derive(Debug, PartialEq, Eq)]
struct Telling {
    /// More than [`CROWD`] `found`, `changed` and warning `noted` events without a stage, counted
    /// together, would tell someone: none of them does.
    crowded: bool,
    /// The changes nobody hears of one by one, which `discovery.scan.finished` tells instead: the
    /// crowded `found`, `changed` and warning `noted` events ([`crowdable`]), and what would tell past
    /// [`EVENT_CAP`] (a `gone` or a `back`; a `noted` only if the caps change, see
    /// [`noted::NOTED_CAP`]).
    untold: usize,
    /// The worst of those: `warning` when one is gone or a warning note, `success` when one is
    /// back, else `info`. `critical` only for a critical note past the cap, which cannot happen
    /// while [`noted::NOTED_CAP`] is below [`EVENT_CAP`]: a critical note is told one by one.
    severity: &'static str,
    /// The kinds of those (`changed`, `gone`, `noted`), sorted: the summary covers their event
    /// types, so a rule or a preference that names one of them takes it.
    covers: Vec<&'static str>,
}

impl Telling {
    /// Whether the crowd keeps `e` quiet: a `found`, a `changed` or a warning `noted` without a
    /// stage, of a crowded scan.
    fn crowds(&self, e: &Event) -> bool {
        self.crowded && crowdable(e)
    }
}

/// Whether a crowd may quiet an item event: a `found`, a `changed`, or a `noted` at `warning`
/// that carries no stage (a rollout or a drained node notes
/// `workload.degraded` on every workload it catches, which one summary tells better than sixty
/// notices). A crowd reaches a rule that names `found`, `changed` or `noted` through the summary's
/// `covers`. A critical `noted` never crowds: it is told one by
/// one, as `gone` and `back` are (a rule may name them alone, and a `back`
/// resolves its `gone`). Neither does a `noted` with a stage: a
/// certificate's appearance is the only notice anyone gets before it ends (its steps are quiet).
/// Appearances can come in a burst: certificates issued in one run cross 21 days
/// together, so a host with 40 domains and a broken renewal tells 40 in one scan, bounded only by
/// [`noted::NOTED_CAP`]. Email and chat group them (the router's pacing); the inbox shows each.
/// That is accepted: each is a distinct certificate ending, which a count would leave unnamed
/// until "the certificate has ended".
fn crowdable(e: &Event) -> bool {
    match e.kind {
        "found" | "changed" => true,
        "noted" => e.noted.as_ref().is_some_and(|n| {
            n.level != ever_one_discovery_api::Level::Critical && n.stage.is_none()
        }),
        _ => false,
    }
}

/// Whether an item event tells someone, crowd and cap aside: not on a place's first scan, not a
/// probe's first look, not a `noted` that only steps a stage down, and not a quiet change of the
/// exposure verdict ([`quiet_verdict`]).
fn tellable(e: &Event, first_scan: bool) -> bool {
    !first_scan && !e.first_look && !e.restaged() && !e.quiet_verdict
}

/// What a scan whose item events are `ordered` (as [`outbox_order`] puts them; the outbox takes
/// the first [`EVENT_CAP`]) tells. A first scan tells nothing; neither does a probe's first look,
/// nor a step of a note's stage.
fn telling(ordered: &[&Event], first_scan: bool) -> Telling {
    let tellable = |e: &Event| tellable(e, first_scan);
    let crowded = ordered
        .iter()
        .filter(|e| tellable(e) && crowdable(e))
        .count()
        > CROWD;
    let untold: Vec<&Event> = ordered
        .iter()
        .enumerate()
        .filter(|(n, e)| tellable(e) && ((crowded && crowdable(e)) || *n >= EVENT_CAP))
        .map(|(_, e)| *e)
        .collect();
    let worst = untold.iter().map(|e| e.worst()).max().unwrap_or(0);
    Telling {
        crowded,
        untold: untold.len(),
        severity: ["info", "success", "warning", "critical"][worst],
        covers: untold
            .iter()
            .map(|e| e.kind)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    }
}

fn json_text<T: serde::Serialize>(value: &T) -> Result<String, OneError> {
    serde_json::to_string(value).map_err(OneError::internal)
}

/// Step 3: folds a validated inventory into the place's stored items in one transaction.
#[allow(
    clippy::too_many_lines,
    reason = "one transaction, read top to bottom: compare, write, announce"
)]
async fn ingest(
    deps: &Deps,
    workspace: WorkspaceId,
    requester: &Requester,
    scan_id: &str,
    source_kind: &str,
    source_id: &str,
    inventory: &Inventory,
) -> Result<Value, OneError> {
    let ws = workspace.to_string();
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    // Waited for, but not for ever: an adoption of the place
    // that began after this scan's claim holds it until it ends.
    if !store::lock_source_within(
        &mut tx,
        workspace,
        source_kind,
        source_id,
        deps.settings.scan_lock_wait(),
    )
    .await?
    {
        let _ = tx.rollback().await;
        return Err(errors::refuse(
            Reason::AdoptionUnderWay,
            "the place was being adopted when the scan's answer came, and nothing was stored: \
             scan again when the adoption is done",
        ));
    }
    let first_scan: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS (SELECT 1 FROM p_discovery.items
                             WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3)
            AND NOT EXISTS (SELECT 1 FROM p_discovery.scans
                             WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3
                               AND status IN ('ok', 'partial'))",
    )
    .bind(&ws)
    .bind(source_kind)
    .bind(source_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(pg)?;

    // What is stored for this place, as much as the comparison needs.
    let rows = sqlx::query(
        "SELECT id, key, kind, name, state, class, fingerprint, probe, missed, notes,
                gone_at IS NOT NULL AS gone,
                notes @> '[{\"code\": \"found.failed\"}]'::jsonb AS found_failed
           FROM p_discovery.items
          WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3",
    )
    .bind(&ws)
    .bind(source_kind)
    .bind(source_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?;
    let mut stored = HashMap::with_capacity(rows.len());
    let mut stored_names = HashMap::with_capacity(rows.len());
    // The notes each key carried at its last scan, to tell what is newly noted (the notes half).
    let mut stored_notes: HashMap<String, Vec<Note>> = HashMap::with_capacity(rows.len());
    for r in &rows {
        let key: String = r.try_get("key").map_err(pg)?;
        let id: String = r.try_get("id").map_err(pg)?;
        let notes: Value = r.try_get("notes").map_err(pg)?;
        stored_notes.insert(
            key.clone(),
            serde_json::from_value(notes).unwrap_or_default(),
        );
        stored_names.insert(
            id.clone(),
            (
                key.clone(),
                r.try_get::<String, _>("kind").map_err(pg)?,
                r.try_get::<String, _>("name").map_err(pg)?,
                r.try_get::<String, _>("state").map_err(pg)?,
                r.try_get::<Option<String>, _>("class").map_err(pg)?,
            ),
        );
        stored.insert(
            key,
            Stored {
                id,
                fingerprint: r.try_get("fingerprint").map_err(pg)?,
                probe: r.try_get("probe").map_err(pg)?,
                missed: r.try_get("missed").map_err(pg)?,
                gone: r.try_get("gone").map_err(pg)?,
                found_failed: r.try_get("found_failed").map_err(pg)?,
            },
        );
    }
    // The probes that have looked at the place before: each that
    // ran `ok` at an earlier scan, and the probe of each stored item.
    let mut looked: HashSet<String> = sqlx::query_scalar(
        "SELECT probe FROM p_discovery.place_probes
          WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3",
    )
    .bind(&ws)
    .bind(source_kind)
    .bind(source_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(pg)?
    .into_iter()
    .collect();
    looked.extend(stored.values().map(|s: &Stored| s.probe.clone()));
    let comparison = compare::compare(inventory, &stored);

    // The stored facts of the items that changed, to name what changed.
    let changed_ids: Vec<String> = comparison
        .seen
        .iter()
        .filter(|(seen, _)| matches!(seen, Seen::Changed | Seen::Back { changed: true }))
        .filter_map(|(_, id)| id.clone())
        .collect();
    let mut old_facts: HashMap<String, Facts> = HashMap::new();
    for chunk in changed_ids.chunks(BATCH) {
        let rows = sqlx::query(
            "SELECT id, name, state, managed, attrs, links, class, product, version, confidence
               FROM p_discovery.items WHERE id = ANY($1) AND workspace_id = $2",
        )
        .bind(chunk)
        .bind(&ws)
        .fetch_all(&mut *tx)
        .await
        .map_err(pg)?;
        for r in &rows {
            let class: Option<String> = r.try_get("class").map_err(pg)?;
            let role = class.map(|class| ever_one_discovery_api::Role {
                class,
                product: r.try_get("product").ok().flatten(),
                version: r.try_get("version").ok().flatten(),
                confidence: r
                    .try_get::<Option<i16>, _>("confidence")
                    .ok()
                    .flatten()
                    .and_then(|c| u8::try_from(c).ok())
                    .unwrap_or(0),
            });
            let attrs: Value = r.try_get("attrs").map_err(pg)?;
            let links: Value = r.try_get("links").map_err(pg)?;
            old_facts.insert(
                r.try_get("id").map_err(pg)?,
                Facts {
                    name: r.try_get("name").map_err(pg)?,
                    state: State::parse(&r.try_get::<String, _>("state").map_err(pg)?),
                    managed: r.try_get("managed").map_err(pg)?,
                    attrs: serde_json::from_value(attrs).unwrap_or_default(),
                    links: serde_json::from_value(links).unwrap_or_default(),
                    role,
                },
            );
        }
    }

    // What each reported item stores as its notes and newly notes: at most `NOTED_CAP` a scan,
    // the rest put off to the next scan with the notes as they were (the notes half).
    let first_looks: Vec<bool> = inventory
        .items
        .iter()
        .zip(&comparison.seen)
        .map(|(item, (seen, _))| is_first_look(first_scan, *seen, &item.probe, &looked))
        .collect();
    let mut item_notes: Vec<ItemNotes<'_>> = inventory
        .items
        .iter()
        .zip(&comparison.seen)
        .zip(&first_looks)
        .map(|((item, (seen, stored_id)), first_look)| {
            let first = first_scan || *first_look;
            let had_found_failed = stored.get(&item.key).is_some_and(|s| s.found_failed);
            let notes = compare::notes_for(item, first, had_found_failed);
            let before = match (seen, stored_id) {
                (Seen::Found, _) | (_, None) => None,
                _ => Some(stored_notes.get(&item.key).map_or(&[][..], Vec::as_slice)),
            };
            ItemNotes {
                before,
                noted: noted::of_item(first, before, &notes),
                notes,
            }
        })
        .collect();
    let put_off = noted::settle(&mut item_notes, noted::NOTED_CAP);

    // Sort every reported item into a write and, maybe, an event.
    let mut inserts: Vec<ItemRow<'_>> = Vec::new();
    let mut full_updates: Vec<ItemRow<'_>> = Vec::new();
    let mut light_updates: Vec<ItemRow<'_>> = Vec::new();
    let mut events: Vec<Event> = Vec::new();
    let (mut found, mut changed, mut back) = (0_i32, 0_i32, 0_i32);
    for (((item, (seen, stored_id)), first_look), settled) in inventory
        .items
        .iter()
        .zip(&comparison.seen)
        .zip(first_looks)
        .zip(item_notes)
    {
        let notes = json_text(&settled.notes)?;
        let event = |kind: &'static str, id: &str, changed: Vec<String>| Event {
            item_id: id.to_owned(),
            kind,
            changed,
            key: item.key.clone(),
            item_kind: item.kind.clone(),
            name: item.name.clone(),
            state: item.state.as_str().to_owned(),
            class: item.role.as_ref().map(|r| r.class.clone()),
            first_look,
            quiet_verdict: false,
            noted: None,
        };
        let names = |id: &str| {
            old_facts
                .get(id)
                .map(|old| compare::changed_facts(old, item))
                .unwrap_or_default()
        };
        let id = match (seen, stored_id) {
            (Seen::Found, _) | (_, None) => {
                let id = ids::item();
                found += 1;
                events.push(event("found", &id, Vec::new()));
                inserts.push(ItemRow {
                    id: id.clone(),
                    item,
                    notes,
                });
                id
            }
            (Seen::Unchanged, Some(id)) => {
                light_updates.push(ItemRow {
                    id: id.clone(),
                    item,
                    notes,
                });
                id.clone()
            }
            (Seen::Changed, Some(id)) => {
                let what = names(id);
                let before = old_facts
                    .get(id)
                    .and_then(|old| old.attrs.get(ever_one_discovery_api::exposure::ATTR))
                    .and_then(Value::as_str);
                let quiet = quiet_verdict(
                    &what,
                    before,
                    item.text(ever_one_discovery_api::exposure::ATTR),
                    item.notes
                        .iter()
                        .any(|n| n.code == ever_one_discovery_api::exposure::UNREAD),
                );
                // The scan's count of changes leaves out the quiet ones, which nobody was told
                // of; the item's history keeps them.
                if !quiet {
                    changed += 1;
                }
                events.push(Event {
                    quiet_verdict: quiet,
                    ..event("changed", id, what)
                });
                full_updates.push(ItemRow {
                    id: id.clone(),
                    item,
                    notes,
                });
                id.clone()
            }
            (Seen::Back { changed: differs }, Some(id)) => {
                back += 1;
                let what = if *differs { names(id) } else { Vec::new() };
                events.push(event("back", id, what));
                full_updates.push(ItemRow {
                    id: id.clone(),
                    item,
                    notes,
                });
                id.clone()
            }
        };
        // What it newly notes, each an event of its own whose `changed` names the code.
        for noted in settled.noted {
            let code = noted.code.clone();
            events.push(Event {
                noted: Some(noted),
                ..event("noted", &id, vec![code])
            });
        }
    }
    let mut gone = 0_i32;
    let mut aged: Vec<(String, i16, bool)> = Vec::new();
    for (id, fate) in &comparison.missing {
        match fate {
            Aging::Keep => {}
            Aging::Miss(n) => aged.push((id.clone(), *n, false)),
            Aging::Gone => {
                gone += 1;
                aged.push((id.clone(), compare::GONE_AFTER, true));
                if let Some((key, kind, name, state, class)) = stored_names.get(id) {
                    events.push(Event {
                        item_id: id.clone(),
                        kind: "gone",
                        changed: Vec::new(),
                        key: key.clone(),
                        item_kind: kind.clone(),
                        name: name.clone(),
                        state: state.clone(),
                        class: class.clone(),
                        first_look: false,
                        quiet_verdict: false,
                        noted: None,
                    });
                }
            }
        }
    }

    // Write.
    for chunk in inserts.chunks(BATCH) {
        insert_items(&mut tx, &ws, source_kind, source_id, scan_id, chunk).await?;
    }
    for chunk in full_updates.chunks(BATCH) {
        update_items(&mut tx, &ws, scan_id, chunk).await?;
    }
    for chunk in light_updates.chunks(BATCH) {
        touch_items(&mut tx, &ws, scan_id, chunk).await?;
    }
    for chunk in aged.chunks(BATCH) {
        sqlx::query(
            "UPDATE p_discovery.items AS i
                SET missed = u.missed,
                    gone_at = CASE WHEN u.gone THEN now() ELSE i.gone_at END
               FROM UNNEST($1::text[], $2::smallint[], $3::bool[]) AS u(id, missed, gone)
              WHERE i.id = u.id AND i.workspace_id = $4",
        )
        .bind(chunk.iter().map(|a| a.0.clone()).collect::<Vec<_>>())
        .bind(chunk.iter().map(|a| a.1).collect::<Vec<_>>())
        .bind(chunk.iter().map(|a| a.2).collect::<Vec<_>>())
        .bind(&ws)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }
    for chunk in events.chunks(BATCH) {
        let changed: Vec<String> = chunk
            .iter()
            .map(|e| json_text(&e.changed))
            .collect::<Result<_, _>>()?;
        sqlx::query(
            "INSERT INTO p_discovery.item_events (workspace_id, item_id, scan_id, kind, changed, first_scan)
             SELECT $1, u.item, $2, u.kind,
                    ARRAY(SELECT jsonb_array_elements_text(u.changed::jsonb)), $3
               FROM UNNEST($4::text[], $5::text[], $6::text[]) WITH ORDINALITY AS u(item, kind, changed, n)
              ORDER BY u.n",
        )
        .bind(&ws)
        .bind(scan_id)
        .bind(first_scan)
        .bind(chunk.iter().map(|e| e.item_id.clone()).collect::<Vec<_>>())
        .bind(chunk.iter().map(|e| e.kind.to_owned()).collect::<Vec<_>>())
        .bind(changed)
        .execute(&mut *tx)
        .await
        .map_err(pg)?;
    }

    // What the place says it carries out in place now, kept with the scan:
    // the plan and every adoption's verbs follow it.
    if let Some(offer) = &inventory.in_place {
        store::keep_offer(&mut tx, workspace, source_kind, source_id, offer).await?;
    }
    store::keep_probes(&mut tx, workspace, source_kind, source_id, inventory).await?;

    // Finish the scan, with the digest of what it stored: the place's next scan sends it, and
    // the place answers "unchanged" when it found the same (spec 080 decision 13). None when a
    // `noted` was put off: what is stored then differs from what the place reported, and its
    // next scan must answer whole so the note is compared again.
    let probes = serde_json::to_value(&inventory.probes).map_err(OneError::internal)?;
    sqlx::query(
        "UPDATE p_discovery.scans
            SET status = $2, finished_at = now(), probes = $3, items = $4, found = $5,
                changed = $6, gone = $7, back = $8, first_scan = $9, truncated = $10,
                scanned_at_ms = $11, took_ms = $12, digest = $13
          WHERE id = $1",
    )
    .bind(scan_id)
    .bind(compare::status(inventory))
    .bind(&probes)
    .bind(i32::try_from(inventory.items.len()).unwrap_or(i32::MAX))
    .bind(found)
    .bind(changed)
    .bind(gone)
    .bind(back)
    .bind(first_scan)
    .bind(inventory.truncated)
    .bind(i64::try_from(inventory.scanned_at_ms).unwrap_or(i64::MAX))
    .bind(i64::try_from(inventory.took_ms).unwrap_or(i64::MAX))
    .bind((put_off == 0).then(|| inventory.digest()))
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let view = store::scan(&mut tx, workspace, scan_id).await?;

    // Announce: the item events (up to the cap, what may tell and what went and came back
    // first), then the scan, which tells what they did not.
    let ordered = outbox_order(&events);
    let tells = telling(&ordered, first_scan);
    let noted_count = events.iter().filter(|e| e.noted.is_some()).count();
    for e in ordered.iter().take(EVENT_CAP) {
        let mut data = json!({
            "id": e.item_id, "key": e.key, "kind": e.item_kind, "name": e.name,
            "state": e.state, "class": e.class, "source_kind": source_kind,
            "source_id": source_id, "scan": scan_id, "changed": e.changed,
            "first_scan": first_scan, "first_look": e.first_look,
            "quiet": !tellable(e, first_scan) || tells.crowds(e),
            "workspace_id": workspace.to_string(),
        });
        if let (Some(n), Some(map)) = (&e.noted, data.as_object_mut()) {
            for (field, value) in [
                ("code", json!(n.code)),
                ("level", json!(n.level_name())),
                ("days", json!(n.days)),
                ("stage", json!(n.stage)),
                ("from_stage", json!(n.from_stage)),
                ("restaged", json!(n.restaged())),
                ("said", json!(n.said)),
            ] {
                map.insert(field.to_owned(), value);
            }
        }
        store::announce(
            &mut tx,
            workspace,
            &format!("discovery.item.{}", e.kind),
            data,
        )
        .await?;
    }
    let omitted = events.len().saturating_sub(EVENT_CAP);
    store::announce(
        &mut tx,
        workspace,
        "discovery.scan.finished",
        store::scan_event(
            &view,
            workspace,
            omitted,
            tells.untold,
            tells.severity,
            &tells.covers,
        ),
    )
    .await?;
    store::audit(
        &mut tx,
        &requester.principal(),
        workspace,
        "discovery.scan",
        scan_id,
        json!({ "source_kind": source_kind, "source_id": source_id, "status": view["status"],
                "items": view["items"], "found": found, "changed": changed, "gone": gone,
                "back": back, "noted": noted_count, "noted_put_off": put_off,
                "first_scan": first_scan,
                "allows": inventory.in_place.as_ref().map(|offer| offer.allows.as_str()) }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(view)
}

/// Step 3 for a place that answered "unchanged" to `known` (spec 080 decision 13): it found what
/// is stored, with the same facts, notes and probe, so a full answer would have found, changed,
/// aged and announced nothing. Every stored item that is not gone is seen again, the place's
/// offer is kept, and the scan is finished with the answer's own probes and times, its `items`
/// the number of items it saw.
///
/// `None`, with nothing written, when what is stored is no longer what `known` describes: the
/// caller then asks the place for its items.
async fn ingest_unchanged(
    place: &Place<'_>,
    inventory: &Inventory,
    known: &str,
) -> Result<Option<Value>, OneError> {
    let Place {
        deps,
        workspace,
        requester,
        scan_id,
        kind: source_kind,
        id: source_id,
        ..
    } = *place;
    let mut tx = deps.pool.begin().await.map_err(pg)?;
    if !store::lock_source_within(
        &mut tx,
        workspace,
        source_kind,
        source_id,
        deps.settings.scan_lock_wait(),
    )
    .await?
    {
        let _ = tx.rollback().await;
        return Err(errors::refuse(
            Reason::AdoptionUnderWay,
            "the place was being adopted when the scan's answer came, and nothing was stored: \
             scan again when the adoption is done",
        ));
    }
    // Read again under the place's lock: the claim kept other scans of the place out, and this
    // proves that what is stored is still what the place was told it holds.
    if store::known_digest(&mut tx, workspace, source_kind, source_id)
        .await?
        .as_deref()
        != Some(known)
    {
        let _ = tx.rollback().await;
        return Ok(None);
    }
    let seen = sqlx::query(
        "UPDATE p_discovery.items SET last_seen = now(), last_scan = $4
          WHERE workspace_id = $1 AND source_kind = $2 AND source_id = $3 AND gone_at IS NULL",
    )
    .bind(workspace.to_string())
    .bind(source_kind)
    .bind(source_id)
    .bind(scan_id)
    .execute(&mut *tx)
    .await
    .map_err(pg)?
    .rows_affected();
    if let Some(offer) = &inventory.in_place {
        store::keep_offer(&mut tx, workspace, source_kind, source_id, offer).await?;
    }
    store::keep_probes(&mut tx, workspace, source_kind, source_id, inventory).await?;
    let probes = serde_json::to_value(&inventory.probes).map_err(OneError::internal)?;
    sqlx::query(
        "UPDATE p_discovery.scans
            SET status = $2, finished_at = now(), probes = $3, items = $4, found = 0,
                changed = 0, gone = 0, back = 0, first_scan = false, truncated = $5,
                scanned_at_ms = $6, took_ms = $7, digest = $8, unchanged = true
          WHERE id = $1",
    )
    .bind(scan_id)
    .bind(compare::status(inventory))
    .bind(&probes)
    .bind(i32::try_from(seen).unwrap_or(i32::MAX))
    .bind(inventory.truncated)
    .bind(i64::try_from(inventory.scanned_at_ms).unwrap_or(i64::MAX))
    .bind(i64::try_from(inventory.took_ms).unwrap_or(i64::MAX))
    .bind(known)
    .execute(&mut *tx)
    .await
    .map_err(pg)?;
    let view = store::scan(&mut tx, workspace, scan_id).await?;
    store::announce(
        &mut tx,
        workspace,
        "discovery.scan.finished",
        store::scan_event(&view, workspace, 0, 0, "info", &[]),
    )
    .await?;
    store::audit(
        &mut tx,
        &requester.principal(),
        workspace,
        "discovery.scan",
        scan_id,
        json!({ "source_kind": source_kind, "source_id": source_id, "status": view["status"],
                "items": view["items"], "found": 0, "changed": 0, "gone": 0, "back": 0,
                "first_scan": false, "unchanged": true,
                "allows": inventory.in_place.as_ref().map(|offer| offer.allows.as_str()) }),
    )
    .await?;
    tx.commit().await.map_err(pg)?;
    Ok(Some(view))
}

/// The columns of a batch of items, as arrays.
struct Columns {
    ids: Vec<String>,
    keys: Vec<String>,
    kinds: Vec<String>,
    names: Vec<String>,
    states: Vec<String>,
    classes: Vec<String>,
    products: Vec<String>,
    versions: Vec<String>,
    confidences: Vec<i16>,
    managed: Vec<bool>,
    attrs: Vec<String>,
    links: Vec<String>,
    notes: Vec<String>,
    fingerprints: Vec<String>,
    probes: Vec<String>,
}

fn columns(rows: &[ItemRow<'_>]) -> Result<Columns, OneError> {
    let mut c = Columns {
        ids: Vec::with_capacity(rows.len()),
        keys: Vec::with_capacity(rows.len()),
        kinds: Vec::with_capacity(rows.len()),
        names: Vec::with_capacity(rows.len()),
        states: Vec::with_capacity(rows.len()),
        classes: Vec::with_capacity(rows.len()),
        products: Vec::with_capacity(rows.len()),
        versions: Vec::with_capacity(rows.len()),
        confidences: Vec::with_capacity(rows.len()),
        managed: Vec::with_capacity(rows.len()),
        attrs: Vec::with_capacity(rows.len()),
        links: Vec::with_capacity(rows.len()),
        notes: Vec::with_capacity(rows.len()),
        fingerprints: Vec::with_capacity(rows.len()),
        probes: Vec::with_capacity(rows.len()),
    };
    for row in rows {
        let item = row.item;
        let role = item.role.as_ref();
        c.ids.push(row.id.clone());
        c.keys.push(item.key.clone());
        c.kinds.push(item.kind.clone());
        c.names.push(item.name.clone());
        c.states.push(item.state.as_str().to_owned());
        // Empty text and -1 stand for "none" in the arrays; the statements turn them into NULL.
        c.classes
            .push(role.map(|r| r.class.clone()).unwrap_or_default());
        c.products
            .push(role.and_then(|r| r.product.clone()).unwrap_or_default());
        c.versions
            .push(role.and_then(|r| r.version.clone()).unwrap_or_default());
        c.confidences
            .push(role.map_or(-1, |r| i16::from(r.confidence)));
        c.managed.push(item.managed);
        c.attrs.push(json_text(&item.attrs)?);
        c.links.push(json_text(&item.links)?);
        c.notes.push(row.notes.clone());
        c.fingerprints.push(item.fingerprint.clone());
        c.probes.push(item.probe.clone());
    }
    Ok(c)
}

async fn insert_items(
    tx: &mut sqlx::PgConnection,
    ws: &str,
    source_kind: &str,
    source_id: &str,
    scan_id: &str,
    rows: &[ItemRow<'_>],
) -> Result<(), OneError> {
    let c = columns(rows)?;
    sqlx::query(
        "INSERT INTO p_discovery.items
             (id, workspace_id, source_kind, source_id, key, kind, name, state, class, product,
              version, confidence, managed, attrs, links, notes, fingerprint, probe, last_scan)
         SELECT u.id, $1, $2, $3, u.key, u.kind, u.name, u.state, NULLIF(u.class, ''),
                NULLIF(u.product, ''), NULLIF(u.version, ''), NULLIF(u.confidence, -1),
                u.managed, u.attrs::jsonb, u.links::jsonb, u.notes::jsonb, u.fingerprint,
                u.probe, $4
           FROM UNNEST($5::text[], $6::text[], $7::text[], $8::text[], $9::text[], $10::text[],
                       $11::text[], $12::text[], $13::smallint[], $14::bool[], $15::text[],
                       $16::text[], $17::text[], $18::text[], $19::text[])
             AS u(id, key, kind, name, state, class, product, version, confidence, managed,
                  attrs, links, notes, fingerprint, probe)",
    )
    .bind(ws)
    .bind(source_kind)
    .bind(source_id)
    .bind(scan_id)
    .bind(c.ids)
    .bind(c.keys)
    .bind(c.kinds)
    .bind(c.names)
    .bind(c.states)
    .bind(c.classes)
    .bind(c.products)
    .bind(c.versions)
    .bind(c.confidences)
    .bind(c.managed)
    .bind(c.attrs)
    .bind(c.links)
    .bind(c.notes)
    .bind(c.fingerprints)
    .bind(c.probes)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}

async fn update_items(
    tx: &mut sqlx::PgConnection,
    ws: &str,
    scan_id: &str,
    rows: &[ItemRow<'_>],
) -> Result<(), OneError> {
    let c = columns(rows)?;
    sqlx::query(
        "UPDATE p_discovery.items AS i
            SET kind = u.kind, name = u.name, state = u.state, class = NULLIF(u.class, ''),
                product = NULLIF(u.product, ''), version = NULLIF(u.version, ''),
                confidence = NULLIF(u.confidence, -1), managed = u.managed,
                attrs = u.attrs::jsonb, links = u.links::jsonb, notes = u.notes::jsonb,
                fingerprint = u.fingerprint, probe = u.probe, last_seen = now(),
                last_scan = $2, missed = 0, gone_at = NULL
           FROM UNNEST($3::text[], $4::text[], $5::text[], $6::text[], $7::text[], $8::text[],
                       $9::text[], $10::smallint[], $11::bool[], $12::text[], $13::text[],
                       $14::text[], $15::text[], $16::text[])
             AS u(id, kind, name, state, class, product, version, confidence, managed, attrs,
                  links, notes, fingerprint, probe)
          WHERE i.id = u.id AND i.workspace_id = $1",
    )
    .bind(ws)
    .bind(scan_id)
    .bind(c.ids)
    .bind(c.kinds)
    .bind(c.names)
    .bind(c.states)
    .bind(c.classes)
    .bind(c.products)
    .bind(c.versions)
    .bind(c.confidences)
    .bind(c.managed)
    .bind(c.attrs)
    .bind(c.links)
    .bind(c.notes)
    .bind(c.fingerprints)
    .bind(c.probes)
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}

/// The items a scan carried unchanged: seen now, never missed, their notes as reported.
async fn touch_items(
    tx: &mut sqlx::PgConnection,
    ws: &str,
    scan_id: &str,
    rows: &[ItemRow<'_>],
) -> Result<(), OneError> {
    sqlx::query(
        "UPDATE p_discovery.items AS i
            SET notes = u.notes::jsonb, probe = u.probe, last_seen = now(), last_scan = $2,
                missed = 0
           FROM UNNEST($3::text[], $4::text[], $5::text[]) AS u(id, notes, probe)
          WHERE i.id = u.id AND i.workspace_id = $1",
    )
    .bind(ws)
    .bind(scan_id)
    .bind(rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.notes.clone()).collect::<Vec<_>>())
    .bind(
        rows.iter()
            .map(|r| r.item.probe.clone())
            .collect::<Vec<_>>(),
    )
    .execute(&mut *tx)
    .await
    .map(|_| ())
    .map_err(pg)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use ever_one_discovery_api::inventory::{Item, Note, ProbeReport, ProbeStatus};
    use ever_one_discovery_api::{Inventory, State};

    use super::{
        CROWD, EVENT_CAP, Event, Telling, is_first_look, outbox_order, quiet_verdict, tellable,
        telling,
    };
    use crate::compare::{self, Seen, Stored};
    use crate::noted::{self, Noted};

    /// A scan whose "unchanged" no longer holds under the place's lock asks
    /// the place again, and still ends before the sweep takes it as abandoned, at the longest
    /// wait for its place a setting allows; its first ask is never cut.
    #[test]
    fn a_scan_asked_twice_ends_before_it_counts_as_abandoned() {
        use super::{
            ABANDONED_AFTER, INGEST_ROOM, LONGEST_SCAN_LOCK_WAIT, SCAN_LOCK_WAIT, SOURCE_TIMEOUT,
            ask_within,
        };

        for wait in [SCAN_LOCK_WAIT, LONGEST_SCAN_LOCK_WAIT] {
            assert_eq!(ask_within(std::time::Duration::ZERO, wait), SOURCE_TIMEOUT);
            // The longest first ask, then the longest wait for the place before the recheck.
            let second = SOURCE_TIMEOUT + wait;
            let within = ask_within(second, wait);
            assert!(!within.is_zero(), "{wait:?}: the second ask has time");
            assert!(
                second + within + wait + INGEST_ROOM <= ABANDONED_AFTER,
                "{wait:?}: {second:?} + {within:?} + {wait:?} + {INGEST_ROOM:?}"
            );
        }
        // No time left: the ask times out at once.
        assert!(ask_within(ABANDONED_AFTER, SCAN_LOCK_WAIT).is_zero());
    }

    /// The place's ask ends in the time `ask_within` leaves, not the
    /// source's own limit: asked three minutes after the claim, a place that never answers is
    /// given up on before the scan would count as abandoned.
    #[tokio::test(start_paused = true)]
    async fn an_ask_ends_in_the_time_its_scan_has_left() {
        use std::time::Duration;

        use async_trait::async_trait;
        use ever_one_core::WorkspaceId;
        use ever_one_discovery_api::{
            DiscoverySource, Inventory, ScanRequest, SourceError, SourceRef,
        };

        use super::{
            ABANDONED_AFTER, Asks, INGEST_ROOM, SCAN_LOCK_WAIT, SOURCE_TIMEOUT, ask_within,
        };

        /// A place that never answers.
        struct Silent;

        #[async_trait]
        impl DiscoverySource for Silent {
            fn kind(&self) -> &'static str {
                "silent"
            }

            fn title(&self) -> &'static str {
                "Silent"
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
                std::future::pending().await
            }
        }

        let claimed = tokio::time::Instant::now();
        let asks = Asks::new(&Silent, WorkspaceId::new(), "place", SCAN_LOCK_WAIT);
        tokio::time::sleep(Duration::from_mins(3)).await;
        let asked = tokio::time::Instant::now();
        let answer = asks.ask(&ScanRequest::default()).await;
        assert!(matches!(answer, Err(SourceError::Offline(_))), "{answer:?}");
        let took = asked.elapsed();
        assert_eq!(took, ask_within(Duration::from_mins(3), SCAN_LOCK_WAIT));
        assert!(took < SOURCE_TIMEOUT, "cut: {took:?}");
        assert!(
            claimed.elapsed() + SCAN_LOCK_WAIT + INGEST_ROOM <= ABANDONED_AFTER,
            "the scan still ends in time"
        );
    }

    fn event(kind: &'static str, n: usize) -> Event {
        Event {
            item_id: format!("dsi_{n}"),
            kind,
            changed: Vec::new(),
            key: format!("unit:{n}"),
            item_kind: "unit".into(),
            name: n.to_string(),
            state: "running".into(),
            class: None,
            first_look: false,
            quiet_verdict: false,
            noted: None,
        }
    }

    fn first_look(kind: &'static str, n: usize) -> Event {
        Event {
            first_look: true,
            ..event(kind, n)
        }
    }

    /// A `noted` of item `n` at `level`, a step down of a stage when `restaged`.
    fn noted_event(n: usize, level: ever_one_discovery_api::Level, restaged: bool) -> Event {
        Event {
            noted: Some(Noted {
                code: "certificate.expiring".into(),
                level,
                days: Some(12),
                stage: Some(14),
                from_stage: restaged.then_some(21),
                said: noted::said("certificate.expiring", Some(12)),
            }),
            changed: vec!["certificate.expiring".into()],
            ..event("noted", n)
        }
    }

    /// A `noted` of item `n` at `level` with no stage: some of a workload's replicas are not ready.
    fn degraded_event(n: usize, level: ever_one_discovery_api::Level) -> Event {
        Event {
            noted: Some(Noted {
                code: "workload.degraded".into(),
                level,
                days: None,
                stage: None,
                from_stage: None,
                said: noted::said("workload.degraded", None),
            }),
            changed: vec!["workload.degraded".into()],
            ..event("noted", n)
        }
    }

    /// A warning `noted` crowds, counted with the found and changed events, and the summary covers
    /// `discovery.item.noted`; a critical one, and one with a stage (a certificate's appearance,
    /// the only notice before it ends), is told one by one, beside any crowd, and they alone never
    /// make one; a step of a stage tells nobody and counts nowhere; and the outbox takes `noted`
    /// first.
    #[test]
    fn a_warning_note_crowds_and_a_critical_or_staged_one_is_told_alone() {
        use ever_one_discovery_api::Level;
        let telling_of = |events: &[Event]| telling(&outbox_order(events), false);
        let summary = |t: &Telling| (t.crowded, t.untold, t.severity, t.covers.clone());
        // A rollout: changes, warning notes, a critical note, a certificate's appearance and a
        // step.
        let mut crowd: Vec<Event> = (0..=CROWD).map(|n| event("changed", n)).collect();
        crowd.extend((0..5).map(|n| degraded_event(100 + n, Level::Warning)));
        crowd.push(degraded_event(150, Level::Critical));
        crowd.push(noted_event(160, Level::Warning, false));
        crowd.push(noted_event(200, Level::Warning, true));
        let tells = telling_of(&crowd);
        assert_eq!(
            summary(&tells),
            (true, CROWD + 6, "warning", vec!["changed", "noted"]),
            "the summary counts the changes and the warning notes, as severe as a warning note"
        );
        let quiet = |e: &Event| tells.crowds(e);
        assert!(
            crowd[CROWD + 1..CROWD + 6].iter().all(quiet),
            "warnings crowd"
        );
        assert!(!quiet(&crowd[CROWD + 6]), "the critical is told one by one");
        assert!(
            !quiet(&crowd[CROWD + 7]),
            "the certificate's appearance is told one by one"
        );
        assert!(crowd[CROWD + 8].restaged() && !crowd[CROWD + 7].restaged());
        // Since staged notes never crowd, only `tellable` keeps a step quiet (the gate of round
        // 3 found this test blind to it).
        assert!(
            !tellable(&crowd[CROWD + 8], false) && tellable(&crowd[CROWD + 7], false),
            "a step tells nobody, the appearance does"
        );
        assert_eq!(
            telling(&outbox_order(&crowd), true).untold,
            0,
            "a first scan tells nothing (it notes nothing either)"
        );
        // Warning notes alone make a crowd past `CROWD`, and count with changes up to it.
        let warnings: Vec<Event> = (0..=CROWD)
            .map(|n| degraded_event(n, Level::Warning))
            .collect();
        assert_eq!(
            summary(&telling_of(&warnings)),
            (true, CROWD + 1, "warning", vec!["noted"])
        );
        assert_eq!(
            summary(&telling_of(&warnings[..CROWD])),
            (false, 0, "info", vec![]),
            "control: `CROWD` warning notes tell one by one"
        );
        let mut both: Vec<Event> = (0..CROWD).map(|n| event("changed", n)).collect();
        both.push(degraded_event(100, Level::Warning));
        assert_eq!(
            summary(&telling_of(&both)),
            (true, CROWD + 1, "warning", vec!["changed", "noted"])
        );
        // A warning other than a certificate's that carries `days` has no stage,
        // so it crowds as any warning does.
        let stale = Note::new("backup.stale", Level::Warning).with("days", 10);
        let mut dated: Vec<Event> = (0..CROWD).map(|n| event("changed", n)).collect();
        dated.push(Event {
            noted: noted::noted(Some(&[]), &[stale]).pop(),
            changed: vec!["backup.stale".into()],
            ..event("noted", 100)
        });
        assert_eq!(
            summary(&telling_of(&dated)),
            (true, CROWD + 1, "warning", vec!["changed", "noted"])
        );
        // Criticals and staged notes never crowd, and steps count nowhere.
        let criticals: Vec<Event> = (0..CROWD + 5)
            .map(|n| degraded_event(n, Level::Critical))
            .collect();
        assert_eq!(summary(&telling_of(&criticals)), (false, 0, "info", vec![]));
        let appearances: Vec<Event> = (0..CROWD + 5)
            .map(|n| noted_event(n, Level::Warning, false))
            .collect();
        assert_eq!(
            summary(&telling_of(&appearances)),
            (false, 0, "info", vec![]),
            "certificates' appearances never crowd"
        );
        let mut staged: Vec<Event> = (0..CROWD).map(|n| event("changed", n)).collect();
        staged.push(noted_event(100, Level::Warning, false));
        assert!(
            !telling_of(&staged).crowded,
            "nor tip a crowd (control: a warning without a stage does, above)"
        );
        let mut steps: Vec<Event> = (0..CROWD).map(|n| event("changed", n)).collect();
        steps.extend((0..5).map(|n| noted_event(100 + n, Level::Warning, true)));
        assert!(!telling_of(&steps).crowded);
        // `noted` goes to the outbox first, before what went.
        let mut first: Vec<Event> = (0..3).map(|n| event("gone", n)).collect();
        first.push(noted_event(9, Level::Warning, false));
        assert_eq!(outbox_order(&first)[0].kind, "noted");
        // A guard, not a path a scan takes: `NOTED_CAP` < `EVENT_CAP` keeps every `noted` within
        // the cap. Were it not, a critical left out would be told by the summary, as severe.
        let past: Vec<Event> = (0..=EVENT_CAP)
            .map(|n| noted_event(n, Level::Critical, false))
            .collect();
        assert_eq!(
            summary(&telling_of(&past)),
            (false, 1, "critical", vec!["noted"])
        );
    }

    /// A probe's first look goes to the outbox after everything that
    /// may tell someone, so the cap never drops a change for a first look's items.
    #[test]
    fn the_event_cap_keeps_what_may_tell_before_a_first_look() {
        let mut events: Vec<Event> = (0..EVENT_CAP).map(|n| first_look("found", n)).collect();
        events.push(first_look("changed", 800));
        events.push(event("found", 900));
        events.push(event("changed", 901));
        let kept: Vec<(&str, bool)> = outbox_order(&events)
            .into_iter()
            .take(EVENT_CAP)
            .map(|e| (e.kind, e.first_look))
            .collect();
        assert_eq!(
            &kept[..3],
            [("changed", false), ("found", false), ("changed", true)]
        );
    }

    /// A change of the exposure verdict alone is quiet
    /// while it does not leave proof; one from a proven verdict (`local`, `private`, `filtered`,
    /// `restricted`) to `unknown`, `public` or none is told. The verdict appearing is quiet, so an
    /// upgrade tells nobody. With another fact, a change is never quiet. Leaving proof for want
    /// of a read is quiet. One row per branch.
    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one row per branch of the rule, read top to bottom"
    )]
    fn a_change_of_the_exposure_verdict_alone_is_quiet_unless_it_leaves_proof() {
        let alone = vec!["exposure".to_owned()];
        let with = vec!["exposure".to_owned(), "state".to_owned()];
        for (what, changed, before, now, quiet) in [
            (
                "a ClusterIP becomes a public load balancer",
                &alone,
                Some("private"),
                Some("public"),
                false,
            ),
            (
                "a loopback bind becomes a wildcard",
                &alone,
                Some("local"),
                Some("unknown"),
                false,
            ),
            (
                "a firewall stops dropping it",
                &alone,
                Some("filtered"),
                Some("unknown"),
                false,
            ),
            (
                "source ranges go away",
                &alone,
                Some("restricted"),
                Some("public"),
                false,
            ),
            (
                "a proven verdict is removed",
                &alone,
                Some("private"),
                None,
                false,
            ),
            (
                "a public load balancer gets source ranges",
                &alone,
                Some("public"),
                Some("restricted"),
                true,
            ),
            (
                "the verdict appears with an upgrade",
                &alone,
                None,
                Some("unknown"),
                true,
            ),
            (
                "the verdict appears proven",
                &alone,
                None,
                Some("local"),
                true,
            ),
            (
                "an old value is replaced",
                &alone,
                Some("internal"),
                Some("unknown"),
                true,
            ),
            (
                "public becomes unknown",
                &alone,
                Some("public"),
                Some("unknown"),
                true,
            ),
            (
                "proof stays proof",
                &alone,
                Some("private"),
                Some("restricted"),
                true,
            ),
            (
                "with another fact",
                &with,
                Some("public"),
                Some("restricted"),
                false,
            ),
            (
                "another fact alone",
                &vec!["state".to_owned()],
                Some("public"),
                Some("public"),
                false,
            ),
            ("no fact named", &Vec::new(), None, None, false),
        ] {
            assert_eq!(quiet_verdict(changed, before, now, false), quiet, "{what}");
        }
        // Proof left only because the Services could not be read (the item
        // carries `exposure.unread`) is quiet; with another fact it is told.
        assert!(
            quiet_verdict(&alone, Some("private"), Some("unknown"), true),
            "a failed read"
        );
        assert!(
            !quiet_verdict(&with, Some("private"), Some("unknown"), true),
            "a failed read and another fact"
        );
        assert!(
            !quiet_verdict(&alone, Some("private"), Some("unknown"), false),
            "the control: read"
        );
        // The note stands for an `unknown` only; going `public` beside it tells.
        assert!(
            !quiet_verdict(&alone, Some("private"), Some("public"), true),
            "going public beside a failed read"
        );
    }

    /// A quiet change of the exposure verdict is outside the crowd (its first appearance changes
    /// every listener and database at once); one that is told tells and crowds as any change does.
    #[test]
    fn a_quiet_change_of_the_verdict_is_outside_the_crowd() {
        let verdict = |n: usize, quiet: bool| Event {
            changed: vec!["exposure".into()],
            quiet_verdict: quiet,
            ..event("changed", n)
        };
        let quiet: Vec<Event> = (0..CROWD * 5).map(|n| verdict(n, true)).collect();
        assert!(quiet.iter().all(|e| !tellable(e, false)), "quiet");
        let tells = telling(&outbox_order(&quiet), false);
        assert_eq!(
            (tells.crowded, tells.untold),
            (false, 0),
            "outside the crowd"
        );
        // Told: one by one, then crowded, as any change.
        assert!(tellable(&verdict(1, false), false));
        let mut events = quiet;
        events.extend((0..=CROWD).map(|n| verdict(1000 + n, false)));
        let tells = telling(&outbox_order(&events), false);
        assert_eq!((tells.crowded, tells.untold), (true, CROWD + 1));
        // The control: a change of another fact still tells.
        assert!(tellable(&event("changed", 3), false));
    }

    /// Quiet changes of the verdict go to the outbox after what may tell, as
    /// a probe's first look does, so more of them than the cap never push out a `found` or a
    /// change that tells.
    #[test]
    fn the_event_cap_keeps_what_may_tell_before_quiet_changes_of_the_verdict() {
        let mut events: Vec<Event> = (0..=EVENT_CAP)
            .map(|n| Event {
                changed: vec!["exposure".into()],
                quiet_verdict: true,
                ..event("changed", n)
            })
            .collect();
        events.push(event("found", 5_000));
        events.push(Event {
            changed: vec!["state".into()],
            ..event("changed", 5_001)
        });
        let kept: Vec<(&str, bool)> = outbox_order(&events)
            .into_iter()
            .take(EVENT_CAP)
            .map(|e| (e.kind, e.quiet_verdict))
            .collect();
        assert_eq!(&kept[..2], [("changed", false), ("found", false)]);
        assert!(kept[2..].iter().all(|(_, quiet)| *quiet));
    }

    /// Up to `CROWD` found
    /// and changed events tell one by one and the scan tells nothing more; past it, none of them
    /// tells and the scan tells them all. What went and what came back never crowds and is never
    /// crowded: it is in the summary only past the cap, which makes it as severe as the worst. The
    /// summary covers exactly the kinds it counts. A first scan and a probe's first look tell
    /// nothing and crowd nothing.
    #[test]
    fn a_crowded_scan_tells_one_summary_instead() {
        let telling_of =
            |events: &[Event], first_scan: bool| telling(&outbox_order(events), first_scan);
        let told =
            |crowded: bool, untold: usize, severity: &'static str, covers: &[&'static str]| {
                Telling {
                    crowded,
                    untold,
                    severity,
                    covers: covers.to_vec(),
                }
            };
        let calm = |untold: usize, severity: &'static str, crowded: bool| {
            told(crowded, untold, severity, &[])
        };
        let mut events: Vec<Event> = (0..CROWD).map(|n| event("changed", n)).collect();
        events.extend((0..300).map(|n| first_look("found", 1000 + n)));
        events.push(event("back", 2000));
        events.push(event("gone", 2001));
        assert_eq!(
            telling_of(&events, false),
            calm(0, "info", false),
            "at the threshold: what went and came back does not count"
        );
        events.push(event("found", 2002));
        let tells = telling_of(&events, false);
        assert_eq!(
            tells,
            told(true, CROWD + 1, "info", &["changed", "found"]),
            "one more"
        );
        assert!(tells.crowds(&event("found", 1)) && tells.crowds(&event("changed", 1)));
        assert!(
            !tells.crowds(&event("gone", 1)) && !tells.crowds(&event("back", 1)),
            "what went and came back still tells one by one"
        );
        assert_eq!(
            telling_of(&events, true),
            calm(0, "info", false),
            "a first scan tells nothing"
        );
        // Past the cap, every found and changed event is crowded, and the summary tells them all.
        let many: Vec<Event> = (0..EVENT_CAP + 60).map(|n| event("changed", n)).collect();
        assert_eq!(
            telling_of(&many, false),
            told(true, EVENT_CAP + 60, "info", &["changed"])
        );
        // What went tells one by one up to the cap; the summary tells the rest, as a warning.
        let torn: Vec<Event> = (0..EVENT_CAP + 30).map(|n| event("gone", n)).collect();
        assert_eq!(
            telling_of(&torn, false),
            told(false, 30, "warning", &["gone"])
        );
        // A calm scan's changes after what went and came back may be past the cap too.
        let mut mixed: Vec<Event> = (0..15).map(|n| event("changed", n)).collect();
        mixed.extend((0..190).map(|n| event("gone", 100 + n)));
        assert_eq!(
            telling_of(&mixed, false),
            told(false, 5, "info", &["changed"])
        );
        // Five of these backs fall past the cap: the summary tells them, and they resolve no gone
        // (a known limit).
        mixed.extend((0..15).map(|n| event("back", 400 + n)));
        assert_eq!(
            telling_of(&mixed, false),
            told(false, 20, "success", &["back", "changed"])
        );
        // A crowd and the cap together: the crowded changes, and what went past the cap.
        let mut both: Vec<Event> = (0..=CROWD).map(|n| event("changed", n)).collect();
        both.extend((0..EVENT_CAP + 10).map(|n| event("gone", 100 + n)));
        assert_eq!(
            telling_of(&both, false),
            told(true, CROWD + 11, "warning", &["changed", "gone"])
        );
    }

    /// A kind's events go to the outbox by key, so a return of
    /// what went tells `back` for the very keys its teardown told `gone`, whatever order the place
    /// lists them in (`gone` comes in key order, `back` in the listing's).
    #[test]
    fn a_return_tells_back_the_keys_told_gone() {
        let mut keys: Vec<usize> = (0..EVENT_CAP + 30).collect();
        keys.sort_by_key(|n| format!("unit:{n}"));
        let gone: Vec<Event> = keys.iter().map(|n| event("gone", *n)).collect();
        let back: Vec<Event> = keys.iter().rev().map(|n| event("back", *n)).collect();
        let told = |events: &[Event]| {
            outbox_order(events)
                .into_iter()
                .take(EVENT_CAP)
                .map(|e| e.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(told(&back), told(&gone));
        assert_ne!(
            back.iter()
                .take(EVENT_CAP)
                .map(|e| e.key.clone())
                .collect::<Vec<_>>(),
            told(&gone),
            "control: in the listing's order, the cap would tell back other keys"
        );
    }

    /// A stored key is never a first look, whatever probe reports
    /// it now. A deployment that k8s lists under `….namespaced` after an RBAC change, and that
    /// started failing in the same window, tells its change and is not marked as found failing;
    /// a key the place never stored, from that probe, is a first look. A probe-less item
    /// never is, whatever else failed in the scan.
    #[test]
    fn a_stored_key_under_a_new_probe_is_no_first_look() {
        let cluster = "k8s.workloads.deployments";
        let namespaced = "k8s.workloads.deployments.namespaced";
        let report = |id: &str, status: ProbeStatus| ProbeReport {
            id: id.into(),
            version: 1,
            status,
            items: 2,
            took_ms: 1,
            note: None,
        };
        let deployment = |name: &str, state: State| {
            let mut item = Item::new("deployment", name, name).in_state(state);
            namespaced.clone_into(&mut item.probe);
            item
        };
        let inventory = Inventory::assemble(
            1,
            1,
            vec![report(namespaced, ProbeStatus::Ok)],
            vec![
                deployment("api", State::Failed),
                deployment("worker", State::Running),
            ],
        );
        let stored = HashMap::from([(
            "deployment:api".to_owned(),
            Stored {
                id: "dsi_api".into(),
                fingerprint: "when it ran".into(),
                probe: cluster.into(),
                missed: 0,
                gone: false,
                found_failed: false,
            },
        )]);
        let looked = HashSet::from([cluster.to_owned()]);
        let comparison = compare::compare(&inventory, &stored);
        let looks: Vec<(&str, Seen, bool)> = inventory
            .items
            .iter()
            .zip(&comparison.seen)
            .map(|(item, (seen, _))| {
                let look = is_first_look(false, *seen, &item.probe, &looked);
                (item.key.as_str(), *seen, look)
            })
            .collect();
        assert_eq!(
            looks,
            vec![
                ("deployment:api", Seen::Changed, false),
                ("deployment:worker", Seen::Found, true),
            ]
        );
        let api = &inventory.items[0];
        assert!(
            compare::notes_for(api, looks[0].2, false)
                .iter()
                .all(|n| n.code != compare::FOUND_FAILED),
            "its failure is news, not something it was already doing"
        );
        assert!(
            !is_first_look(true, Seen::Found, namespaced, &looked),
            "a first scan is no first look: it tells nothing anyway"
        );

        assert!(
            !is_first_look(false, Seen::Found, "", &HashSet::new()),
            "a probe-less item at a place nothing looked at"
        );
        assert!(
            !is_first_look(false, Seen::Found, "", &looked),
            "a probe-less item where another probe looked"
        );
    }

    #[test]
    fn the_event_cap_keeps_what_went_and_came_back_before_what_was_found() {
        // Found events are made first and gone ones last, as ingest makes them; an item's noted
        // comes after its own event.
        let mut events: Vec<Event> = (0..EVENT_CAP).map(|n| event("found", n)).collect();
        events.push(event("changed", 900));
        events.push(noted_event(
            900,
            ever_one_discovery_api::Level::Warning,
            false,
        ));
        events.push(event("back", 901));
        events.push(event("gone", 902));
        let kept: Vec<&str> = outbox_order(&events)
            .into_iter()
            .take(EVENT_CAP)
            .map(|e| e.kind)
            .collect();
        assert_eq!(&kept[..4], ["noted", "gone", "back", "changed"]);
        assert_eq!(
            kept.iter().filter(|k| **k == "found").count(),
            EVENT_CAP - 4
        );
        // Control: in the order they were made, the cap would drop all three.
        assert!(!events.iter().take(EVENT_CAP).any(|e| e.kind == "gone"));
    }
}
