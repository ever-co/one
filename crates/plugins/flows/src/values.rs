//! The secret values a workspace keeps at its own level, as one redactor per workspace (spec 082 /
//! H61; the paged workspace secrets).
//!
//! Every step's filter holds the workspace's own secret values: a step on no resource could have
//! read any of them, and a resource's configuration never holds every workspace value a step on it
//! can print. They are read a page at a time through the configuration contract, with no limit,
//! and built once into one redactor that every step of the workspace shares, in every filter of
//! this process. It is read again only when it no longer holds: the secrets plugin moves the
//! workspace's generation in the transaction of every change that sends `variables.changed` or
//! `bindings.changed` for it, and each use reads that one number first (the filter reads it and
//! keys the resources' part of the filter with it too, [`crate::env`]). A redactor nobody used for
//! an hour is forgotten at the next use of any.
//!
//! Why a generation and not the event itself: a durable consumer of the event runs in one process
//! (its cursor is shared), so every other process would keep a redactor that misses a value set
//! since. The generation is read where the redactor is used, in whichever process that is, and it
//! moves before the change's transaction commits, so the lines a step writes after the change are
//! filtered with the new value.
//!
//! A resolver that cannot tell its generation (`None`) gets today's bound: a redactor is kept for
//! [`crate::env::FILTER_TTL`] and read again when a filter must be fresh.
//!
//! A value replaced or removed (a set, a rotation, an unset) stays in the redactor while a step
//! that read it may still print it. The rule: every value of the workspace (every
//! scope) retired at or after the start of its oldest run still running or waiting, less a minute
//! for the clocks of two stores. A step holds only values that were current at some moment after
//! its run started, so a value retired before the oldest such run started is held by none, and with
//! no run going nothing retired is kept. A replay or a child run counts from the start of the
//! oldest run above it (its original, its parent, theirs): what it was handed was current at
//! some moment after that run began. Not a fixed window: one long enough for the longest run
//! (seven days) would keep a week of old values in every workspace, running or not. The rule is
//! read when the redactor is built: every retirement moves the generation, so a later one rebuilds
//! it, and a run that starts later holds nothing retired before it started, unless a run above it
//! began earlier: a kept redactor serves only while what its build read reaches back to the oldest
//! such start ([`reach`]), else it is built again.
//!
//! Each build is bounded: its patterns, the retired values it reads
//! counted, are counted against a [`Budget`] before anything is built, and reading and building
//! take at most a deadline ([`RedactLimits`]). Past the budget, the redactor withholds whatever it
//! filters, saying so, and is kept as any build is (the same values give the same answer). Past the
//! deadline, the use that waited gets one that withholds, saying so; the build goes on in its own
//! task and is kept for the next use when it ends, so a slow resolver is not read again by every
//! use that waits for it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ever_one_core::{OneError, WorkspaceId};
use ever_one_secrets_api::SecretValue;
use ever_one_secrets_api::config::{ConfigResolver, SecretsPage};
use ever_one_secrets_api::redact::{Budget, Redactor, Room, Unbuilt};
use sqlx::PgPool;
use time::OffsetDateTime;

use crate::env::FILTER_TTL;
use crate::store::pg;

/// The most names one page asks for.
pub(crate) const PAGE: usize = 500;
/// The most pages one build reads (five million values): a resolver whose cursor never ends fails
/// the build rather than loop.
const MAX_PAGES: usize = 10_000;
/// How long a redactor nobody used is kept.
const IDLE: Duration = Duration::from_hours(1);
/// The most workspaces whose redactor is kept at once; past it the one used longest ago goes.
const WORKSPACES: usize = 1_024;
/// The most memory the workspaces' idle redactors kept take together, other than the caller's: past
/// it the idle one used longest ago goes, as past [`WORKSPACES`], whatever its age. About one and a
/// half redactors at [`Budget::DEFAULT`] (some 370 MB of matcher each); one that went is built
/// again at its workspace's next use, and that use is withheld, saying so, should the build miss
/// its deadline. The idle ones are bounded on their own, whatever the others weigh: a slot whose
/// build is under way keeps its old redactor and is never forgotten, and the caller's is what its
/// call reads, so neither takes room from the idle ones, and heavy rebuilds or a heavy caller never
/// squeeze them out. What this bounds is those idle redactors: the ones being
/// rebuilt, the caller's, one heavier than the bound alone, and those that went but are still held
/// by their uses come on top, and the builds going are bounded by the process's gate. The
/// resources' parts are bounded apart (`env::FILTER_BYTES`).
const KEPT_BYTES: usize = 512 << 20;
/// How much earlier than the oldest running run's start retired values are read from: the runs
/// and the variables may be kept by two stores whose clocks differ a little.
const SKEW: time::Duration = time::Duration::minutes(1);
/// How long reading and building one part of a step's filter may take ([`RedactLimits`]): above
/// the build of a value set at the budget (about 17 to 23 s on a loaded machine, from the measure
/// on [`Budget::DEFAULT`]), and with both parts at it, under the minute a
/// step's poll may take. A thin margin, kept: past it a use is
/// withheld, never kept in plain text, and the build goes on and is kept for the next use (one at
/// a time), so a slow machine costs the uses meanwhile a marker; a longer deadline would hold
/// each such use longer, and with both parts a poll past its minute. It includes the wait for room
/// in the process's matcher builds, within the workspace's share of them: a resources part that
/// finds no room by its use's deadline gives up and is not kept, so the next use tries again; the
/// workspace's part waits for its room, since it is kept.
pub(crate) const DEADLINE: Duration = Duration::from_secs(25);

/// The bounds of a step's filter (spec 082 / H61): what each of its
/// redactors may be built from ([`Budget`]: the workspace's values with the retired ones a run
/// going keeps, or the values of the resources a step acts on), and how long reading and building
/// each part may take. Past either, the step's lines are withheld with a marker that names the
/// bound, never kept in plain text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RedactLimits {
    /// What one redactor may be built from.
    pub(crate) budget: Budget,
    /// How long reading and building one part of a filter may take.
    pub(crate) deadline: Duration,
}

impl RedactLimits {
    /// The plugin's bounds (shorter in a harness test).
    pub(crate) const DEFAULT: Self = Self {
        budget: Budget::DEFAULT,
        deadline: DEADLINE,
    };
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A redactor built from a workspace's values, and what it was built at.
#[derive(Clone)]
struct Built {
    redactor: Arc<Redactor>,
    /// The workspace's generation, read before its pages were.
    generation: Option<i64>,
    /// When its pages began to be read.
    at: Instant,
    /// Where its build read the values retired since ([`active_since`], already less [`SKEW`]), or
    /// `None` when no run was going as it read them, so it read none. What the build read, not the
    /// reach it was asked for: a run that ends during the build makes this later.
    read_since: Option<OffsetDateTime>,
}

impl Built {
    /// Whether it still holds at `generation`: the same number, or, when the resolver cannot tell,
    /// young enough and not asked to be fresh.
    fn holds(&self, generation: Option<i64>, fresh: bool) -> bool {
        match (self.generation, generation) {
            (Some(was), Some(now)) => was == now,
            _ => !fresh && self.at.elapsed() < FILTER_TTL,
        }
    }

    /// Whether it reaches back to `reach`, the start of the oldest run above a run going now: its
    /// build read the values retired since [`SKEW`] before then, or earlier, as that run's filter
    /// reads them ([`active_since`]), or no such run is going. One past its budget must also have
    /// read back no further than `since`, where a build would read from now ([`active_since`]):
    /// otherwise what took it past may count no more, and it is built again (it withheld until the
    /// workspace's values next changed).
    fn reaches(&self, (reach, since): (Option<OffsetDateTime>, Option<OffsetDateTime>)) -> bool {
        let far_enough =
            reach.is_none_or(|reach| self.read_since.is_some_and(|read| read <= reach - SKEW));
        let no_further = self.redactor.unbuilt().is_none()
            || match (self.read_since, since) {
                (Some(read), Some(since)) => since <= read,
                (Some(_), None) => false,
                (None, _) => true,
            };
        far_enough && no_further
    }
}

/// One workspace's place in the cache: one build at a time.
struct Slot {
    building: Arc<tokio::sync::Mutex<()>>,
    built: Option<Built>,
    used: Instant,
}

/// The redactors of this process's workspaces ([`WorkspaceValues::redactor`]).
#[derive(Clone, Default)]
pub(crate) struct WorkspaceValues {
    slots: Arc<Mutex<HashMap<WorkspaceId, Slot>>>,
    /// The pages read so far (a redactor reused reads none).
    pages: Arc<AtomicU64>,
    /// The parts of the filters past their budget that their workspaces were told of.
    pub(crate) told: Told,
}

/// The most parts of one workspace's filters remembered as told ([`Told`]); past it, that
/// workspace's are forgotten, so each of them is told again once.
const TOLD: usize = 256;

/// The most workspaces whose told parts are remembered ([`Told`]); past it, another workspace's
/// are forgotten.
const TOLD_WORKSPACES: usize = 4_096;

/// The parts of workspaces' filters past their budget that their workspaces were told of: by
/// workspace, its parts by key (`workspace`, or a resources part's cache key with no generation:
/// its sorted resources), so a part is not told of at every build that finds it still past (once
/// a minute for each run on an over-budget resource). Each workspace's are bounded on their own
/// (with one set for every workspace, a workspace that made more parts than it held would have
/// every workspace's told again).
#[derive(Clone, Default)]
pub(crate) struct Told(Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>);

impl Told {
    /// Whether `workspace`'s part `part` goes past its budget with this build (`unbuilt`, why it
    /// built nothing): it was not past at its last build in this process, so the workspace is
    /// told. A build within the budget forgets it, so going past again tells again.
    pub(crate) fn changed(&self, workspace: &str, part: &str, unbuilt: Option<&Unbuilt>) -> bool {
        let mut told = lock(&self.0);
        if !matches!(unbuilt, Some(Unbuilt::Budget { .. })) {
            let emptied = told.get_mut(workspace).is_some_and(|parts| {
                parts.remove(part);
                parts.is_empty()
            });
            if emptied {
                told.remove(workspace);
            }
            return false;
        }
        if told.len() >= TOLD_WORKSPACES
            && !told.contains_key(workspace)
            && let Some(other) = told.keys().next().cloned()
        {
            told.remove(&other);
        }
        let parts = told.entry(workspace.to_owned()).or_default();
        if parts.len() >= TOLD && !parts.contains(part) {
            parts.clear();
        }
        parts.insert(part.to_owned())
    }
}

impl WorkspaceValues {
    /// The redactor of `workspace`'s own secret values, and of every value retired since its
    /// oldest running run began: the one kept when it still holds at `generation` (the
    /// workspace's number, which the caller read just before), else built from every page within
    /// `limits`. `fresh` asks for values read after this call began when the resolver
    /// cannot tell its generation. Past the budget, it withholds whatever it filters; past the
    /// deadline, this call gets one that withholds, and the build goes on to be kept.
    ///
    /// # Errors
    /// The resolver's: a value that cannot be read now fails the whole build (nothing is kept, the
    /// next call reads again). A value its backend refuses for good is left out with a warning.
    pub(crate) async fn redactor(
        &self,
        config: &ConfigResolver,
        pool: &PgPool,
        workspace: WorkspaceId,
        (generation, fresh): (Option<i64>, bool),
        limits: RedactLimits,
    ) -> Result<Arc<Redactor>, OneError> {
        let task = tokio::spawn({
            let (this, config, pool) = (self.clone(), config.clone(), pool.clone());
            async move {
                this.kept_or_built(
                    &config,
                    &pool,
                    workspace,
                    (generation, fresh),
                    limits.budget,
                )
                .await
            }
        });
        match tokio::time::timeout(limits.deadline, task).await {
            Ok(Ok(built)) => built,
            Ok(Err(stopped)) => Err(build_stopped("the workspace's secret values", &stopped)),
            Err(_) => {
                tracing::warn!(workspace = %workspace, deadline = ?limits.deadline, "flows: the workspace's secret values were not read and built in time; these log lines are withheld");
                Ok(Arc::new(Redactor::withheld(Unbuilt::Deadline(
                    limits.deadline,
                ))))
            }
        }
    }

    /// [`Self::redactor`] with no deadline: the one kept, else built within `budget`.
    async fn kept_or_built(
        &self,
        config: &ConfigResolver,
        pool: &PgPool,
        workspace: WorkspaceId,
        (generation, fresh): (Option<i64>, bool),
        budget: Budget,
    ) -> Result<Arc<Redactor>, OneError> {
        let asked = Instant::now();
        let reach = reach(pool, workspace).await?;
        let reach = (reach, active_since(pool, workspace).await?);
        let building = match kept(
            &mut lock(&self.slots),
            workspace,
            (generation, reach),
            fresh,
            asked,
        ) {
            Ok(redactor) => return Ok(redactor),
            Err(building) => building,
        };
        let _one_at_a_time = building.lock().await;
        // The build it waited for serves it when it holds at this call's number, or, when the
        // resolver cannot tell its number, when it began after this call did (a burst at one number
        // shares one build).
        if let Some(built) = lock(&self.slots)
            .get(&workspace)
            .and_then(|slot| slot.built.clone())
            .filter(|b| b.holds(generation, fresh) || (b.at >= asked && b.holds(generation, false)))
            .filter(|b| b.reaches(reach))
        {
            return Ok(built.redactor);
        }
        let at = Instant::now();
        let (redactor, read_since) = self.read(config, pool, workspace, budget).await?;
        let redactor = Arc::new(redactor);
        let mut slots = lock(&self.slots);
        let now = Instant::now();
        land(
            &mut slots,
            workspace,
            Built {
                redactor: redactor.clone(),
                generation,
                at,
                read_since,
            },
            now,
        );
        forget_idle(&mut slots, now);
        Ok(redactor)
    }

    /// Every page of `workspace`'s values, then of the values retired since its oldest running
    /// run began ([`active_since`]), built into one redactor within `budget`, off the runtime's
    /// threads, and that start (`None`: no run was going, and nothing retired was read).
    async fn read(
        &self,
        config: &ConfigResolver,
        pool: &PgPool,
        workspace: WorkspaceId,
        budget: Budget,
    ) -> Result<(Redactor, Option<OffsetDateTime>), OneError> {
        let mut values = Vec::new();
        let mut unread = Vec::new();
        self.read_pages(config, workspace, None, &mut values, &mut unread)
            .await?;
        let since = active_since(pool, workspace).await?;
        if let Some(since) = since {
            self.read_pages(config, workspace, Some(since), &mut values, &mut unread)
                .await?;
        }
        if !unread.is_empty() {
            // The workspace's own values, and values of any scope retired while a run goes whose
            // version is past its backend's retention.
            tracing::warn!(names = ?unread, "flows: secret values that do not read (the workspace's own, or retired ones of any scope) are left out of every step's filter");
        }
        // Within the workspace's share of the process's matcher builds, waiting for room as long
        // as it takes: what it builds is kept.
        let room = Room::of(workspace.to_string());
        let redactor = tokio::task::spawn_blocking(move || {
            Redactor::within_for(
                &room,
                values.iter().map(|(name, value)| (name.as_str(), value)),
                std::iter::empty(),
                std::iter::empty(),
                budget,
            )
        })
        .await
        .map_err(|stopped| build_stopped("the workspace's secret values", &stopped))?;
        if let Some(why) = redactor.unbuilt() {
            tracing::warn!(workspace = %workspace, why = %why, "flows: the workspace's secret values were not built into a filter; every step's lines are withheld");
        }
        if self
            .told
            .changed(&workspace.to_string(), "workspace", redactor.unbuilt())
            && let Some(why) = redactor.unbuilt()
        {
            tell_past_budget(pool, workspace, "workspace", why, &[]).await;
        }
        Ok((redactor, since))
    }

    /// Every page of `workspace`'s current values (`retired_since` `None`) or of those retired
    /// since then, added to `values` and `unread`.
    async fn read_pages(
        &self,
        config: &ConfigResolver,
        workspace: WorkspaceId,
        retired_since: Option<OffsetDateTime>,
        values: &mut Vec<(String, SecretValue)>,
        unread: &mut Vec<String>,
    ) -> Result<(), OneError> {
        let mut after: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let page: SecretsPage = match retired_since {
                None => {
                    config
                        .workspace_secrets_page(workspace, after.as_deref(), PAGE)
                        .await?
                }
                Some(since) => {
                    config
                        .retired_secrets_page(workspace, since, after.as_deref(), PAGE)
                        .await?
                }
            };
            self.pages.fetch_add(1, Ordering::Relaxed);
            values.extend(page.values);
            unread.extend(page.unread);
            match page.next {
                Some(next) if after.as_deref() == Some(next.as_str()) => {
                    return Err(OneError::Internal(
                        "the workspace's secret values: a page names itself as the next".into(),
                    ));
                }
                Some(next) => after = Some(next),
                None => return Ok(()),
            }
        }
        Err(OneError::Internal(format!(
            "the workspace's secret values: more than {MAX_PAGES} pages"
        )))
    }

    /// Forgets every redactor (a new process starts with none).
    #[cfg(feature = "harness")]
    pub(crate) fn clear(&self) {
        lock(&self.slots).clear();
    }

    /// The pages read so far.
    #[cfg(feature = "harness")]
    pub(crate) fn pages(&self) -> u64 {
        self.pages.load(Ordering::Relaxed)
    }
}

/// Tells `workspace`'s members that a `part` of its steps' filters (`workspace`, or `resources`:
/// those of `targets`) passes its budget, saying the bound and what was counted, in a
/// `flows.filter.withheld` event: every line, reason, output and
/// notice it filters is withheld until its values shrink, which trades their availability, never
/// their secrecy. Nothing for any other reason; best
/// effort, a failure is logged.
pub(crate) async fn tell_past_budget(
    pool: &PgPool,
    workspace: WorkspaceId,
    part: &str,
    why: &Unbuilt,
    targets: &[&str],
) {
    let Unbuilt::Budget {
        bytes,
        patterns,
        budget,
    } = why
    else {
        return;
    };
    let data = serde_json::json!({
        "id": workspace.to_string(), "part": part, "bound": "budget", "bytes": bytes,
        "patterns": patterns,
        "budget_bytes": budget.bytes, "budget_patterns": budget.patterns, "targets": targets,
    });
    let told = async {
        let mut tx = pool.begin().await.map_err(pg)?;
        crate::store::announce(&mut tx, workspace, "flows.filter.withheld", data).await?;
        tx.commit().await.map_err(pg)
    }
    .await;
    if let Err(e) = told {
        tracing::warn!(workspace = %workspace, error = %e, "flows: the workspace's members could not be told that its filter passes its budget");
    }
}

/// When the oldest run of `workspace` still running or waiting began, less [`SKEW`], a replay or a
/// child run counting from the start of the oldest run above it: values retired since may
/// still be printed by one of its steps. `None` when no run is going.
async fn active_since(
    pool: &PgPool,
    workspace: WorkspaceId,
) -> Result<Option<OffsetDateTime>, OneError> {
    let oldest: Option<OffsetDateTime> = sqlx::query_scalar(
        "SELECT min(least(origin_at, coalesce(started_at, created_at))) FROM p_flows.runs
          WHERE workspace_id = $1 AND status IN ('running', 'waiting')",
    )
    .bind(workspace.to_string())
    .fetch_one(pool)
    .await
    .map_err(pg)?;
    Ok(oldest.map(|at| at - SKEW))
}

/// When the oldest run above a run of `workspace` still running or waiting began: a replay
/// or a child run counts from it, which may be long before it started, so a redactor built before
/// it started may not reach back that far. `None` when no such run is going.
async fn reach(pool: &PgPool, workspace: WorkspaceId) -> Result<Option<OffsetDateTime>, OneError> {
    sqlx::query_scalar(
        "SELECT min(origin_at) FROM p_flows.runs
          WHERE workspace_id = $1 AND status IN ('running', 'waiting')",
    )
    .bind(workspace.to_string())
    .fetch_one(pool)
    .await
    .map_err(pg)
}

/// The workspace's place in the cache: its generation, and how far back its runs reach and what
/// retired values they read from ([`Built::reaches`]).
type Asked = (
    Option<i64>,
    (Option<OffsetDateTime>, Option<OffsetDateTime>),
);

/// What a call at `asked` finds for `workspace` in `slots`: the redactor when it still holds at
/// `generation` and reaches back to `reach`, else the lock its build takes (its slot made
/// when it had none). Every call forgets the redactors nobody used for [`IDLE`] first (not only
/// after a build).
fn kept(
    slots: &mut HashMap<WorkspaceId, Slot>,
    workspace: WorkspaceId,
    at: Asked,
    fresh: bool,
    asked: Instant,
) -> Result<Arc<Redactor>, Arc<tokio::sync::Mutex<()>>> {
    kept_within(slots, workspace, at, fresh, asked, KEPT_BYTES)
}

/// [`kept`] within `bytes` of the redactors kept ([`forget_within`]). The caller's slot counts as
/// used now and is never what its own call forgets: forgetting came
/// first, so a call could forget the redactor it was about to read and build it again.
fn kept_within(
    slots: &mut HashMap<WorkspaceId, Slot>,
    workspace: WorkspaceId,
    (generation, reach): Asked,
    fresh: bool,
    asked: Instant,
    bytes: usize,
) -> Result<Arc<Redactor>, Arc<tokio::sync::Mutex<()>>> {
    if let Some(slot) = slots.get_mut(&workspace) {
        slot.used = asked;
    }
    forget_within(slots, asked, bytes, Some(workspace));
    let slot = slots.entry(workspace).or_insert_with(|| Slot {
        building: Arc::new(tokio::sync::Mutex::new(())),
        built: None,
        used: asked,
    });
    slot.used = asked;
    if let Some(built) = slot
        .built
        .as_ref()
        .filter(|b| b.holds(generation, fresh) && b.reaches(reach))
    {
        return Ok(built.redactor.clone());
    }
    Err(slot.building.clone())
}

/// Forgets the redactors nobody used for [`IDLE`] before `now` and, past [`WORKSPACES`] or
/// [`KEPT_BYTES`] of them, the one used longest ago; never a slot whose build is under way.
fn forget_idle(slots: &mut HashMap<WorkspaceId, Slot>, now: Instant) {
    forget_within(slots, now, KEPT_BYTES, None);
}

/// Keeps `built` in `workspace`'s slot, when it still has one, as used now: its last use was the
/// call that began its build, so a build that had just landed was the first the bound forgot.
fn land(
    slots: &mut HashMap<WorkspaceId, Slot>,
    workspace: WorkspaceId,
    built: Built,
    now: Instant,
) {
    if let Some(slot) = slots.get_mut(&workspace) {
        slot.built = Some(built);
        slot.used = now;
    }
}

/// Whether no build is under way in `slot`: the cache alone holds its build lock.
fn idle(slot: &Slot) -> bool {
    Arc::strong_count(&slot.building) == 1
}

/// The memory `slot`'s redactor holds ([`Redactor::memory`]; none before its first build).
fn memory(slot: &Slot) -> usize {
    slot.built.as_ref().map_or(0, |b| b.redactor.memory())
}

/// [`forget_idle`] within `bytes` of the idle redactors' memory ([`Redactor::memory`]), never
/// forgetting `keep` (the caller's). Only the idle slots other than `keep` count, on their own,
/// whatever the others weigh: a slot whose build is under way is never forgotten (one just built
/// among them: its build holds its slot), and `keep` is what its call reads, so counting them left
/// the idle ones what they did not take, and with them just under `bytes`, or a heavy caller, every
/// idle one went on every call.
fn forget_within(
    slots: &mut HashMap<WorkspaceId, Slot>,
    now: Instant,
    bytes: usize,
    keep: Option<WorkspaceId>,
) {
    slots.retain(|_, slot| !idle(slot) || now.saturating_duration_since(slot.used) < IDLE);
    let forgettable = forgettable(slots, keep);
    forget_from(slots, forgettable, bytes);
}

/// The slots [`forget_within`] may forget, the idle ones other than `keep`, used longest ago
/// first, each with its weight: one snapshot, taken under the cache's lock. A build's task lets go
/// of its slot's build lock after the cache's, so a slot can turn idle during a call; one that does
/// is neither forgotten by that call nor left out of its weight.
fn forgettable(
    slots: &HashMap<WorkspaceId, Slot>,
    keep: Option<WorkspaceId>,
) -> Vec<(WorkspaceId, usize)> {
    let mut found: Vec<(Instant, WorkspaceId, usize)> = slots
        .iter()
        .filter(|(workspace, slot)| idle(slot) && Some(**workspace) != keep)
        .map(|(workspace, slot)| (slot.used, *workspace, memory(slot)))
        .collect();
    found.sort_unstable_by_key(|(used, _, _)| *used);
    found
        .into_iter()
        .map(|(_, workspace, weight)| (workspace, weight))
        .collect()
}

/// Forgets from `forgettable` ([`forgettable`]), in its order, until the slots are at most
/// [`WORKSPACES`] and what is left of it weighs at most `bytes`. Its weight is its own sum and each
/// slot forgotten takes its own share off it, so it never goes below zero (the weight was summed
/// over the slots idle before and taken off for one idle after).
fn forget_from(
    slots: &mut HashMap<WorkspaceId, Slot>,
    forgettable: Vec<(WorkspaceId, usize)>,
    bytes: usize,
) {
    let mut weight: usize = forgettable.iter().map(|(_, weight)| weight).sum();
    for (workspace, gone) in forgettable {
        if slots.len() <= WORKSPACES && weight <= bytes {
            break;
        }
        slots.remove(&workspace);
        weight = weight.saturating_sub(gone);
    }
}

/// The error of a build of `what` whose task stopped before it was done: whether it panicked or
/// was cancelled, never the task's error written out. That carries the panic's message, and a
/// panic while patterns are made from a value can quote up to 256 bytes of it; the error is
/// logged where it is met.
pub(crate) fn build_stopped(what: &str, stopped: &tokio::task::JoinError) -> OneError {
    let how = if stopped.is_panic() {
        "it panicked"
    } else {
        "it was cancelled"
    };
    OneError::Internal(format!("{what}: their build stopped ({how})"))
}

#[cfg(test)]
mod tests {
    use super::{
        Built, FILTER_TTL, IDLE, SKEW, Slot, TOLD, Told, build_stopped, forget_from, forget_within,
        forgettable, kept, kept_within, land,
    };
    use ever_one_core::WorkspaceId;
    use ever_one_secrets_api::SecretValue;
    use ever_one_secrets_api::config::RETIRED_KEPT;
    use ever_one_secrets_api::redact::{Budget, Redactor};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// One workspace's parts past their budget, however many, never
    /// make another workspace's be told again: each workspace's are bounded on their own. With one
    /// set for every workspace, a workspace that made more parts than it held would clear it for
    /// all. Controls: a part stays told while it stays past, and is told again once it was
    /// within its budget.
    #[test]
    fn one_workspaces_many_parts_never_make_anothers_be_told_again() {
        let value = SecretValue::new("a-value-past-a-budget-of-one-byte");
        let tight = Budget {
            bytes: 1,
            patterns: 1,
        };
        let redactor = Redactor::within([("A", &value)], [], [], tight);
        let Some(past) = redactor.unbuilt() else {
            panic!("a value past a budget of one byte builds nothing");
        };
        let told = Told::default();
        let first = told.changed("ws_b", "workspace", Some(past));
        for n in 0..=TOLD {
            told.changed(
                "ws_a",
                &format!("ws_a:run-filter:[\"res_{n}\"]"),
                Some(past),
            );
        }
        let again = told.changed("ws_b", "workspace", Some(past));
        let within = told.changed("ws_b", "workspace", None);
        let past_again = told.changed("ws_b", "workspace", Some(past));
        assert_eq!(
            (first, again, within, past_again),
            (true, false, false, true),
            "(told first, told again after another workspace's many parts, within, past again)"
        );
    }

    /// A redactor nobody used for an hour goes at the next use of
    /// any workspace's redactor, not only after a build (controls: one used within the hour, and
    /// one whose build is under way, stay).
    #[test]
    fn an_idle_redactor_goes_at_the_next_use_of_any() {
        let now = Instant::now();
        let long_ago = now
            .checked_sub(IDLE + Duration::from_secs(1))
            .expect("an hour ago");
        let slot = |used| Slot {
            building: Arc::new(tokio::sync::Mutex::new(())),
            built: Some(built(Some(1))),
            used,
        };
        let (idle, recent, busy, asking) = (
            WorkspaceId::new(),
            WorkspaceId::new(),
            WorkspaceId::new(),
            WorkspaceId::new(),
        );
        let mut slots = HashMap::new();
        slots.insert(idle, slot(long_ago));
        slots.insert(recent, slot(now));
        let building = slot(long_ago);
        let _under_way = building.building.clone();
        slots.insert(busy, building);
        assert!(
            kept(&mut slots, asking, (Some(1), (None, None)), false, now).is_err(),
            "nothing built for it yet"
        );
        assert!(!slots.contains_key(&idle), "unused for over an hour: gone");
        for stays in [recent, busy, asking] {
            assert!(slots.contains_key(&stays));
        }
    }

    fn built(generation: Option<i64>) -> Built {
        Built {
            redactor: Arc::new(Redactor::new([])),
            generation,
            at: Instant::now(),
            read_since: None,
        }
    }

    /// The workspaces' redactors kept are bounded by their memory, not
    /// only by their number: past the bytes, the idle one used longest ago goes until the idle
    /// ones fit; the one under way never goes, and takes none of their room (the one just built is
    /// among them). Bounded by their number alone, 1,024 would be kept whatever they weighed, each
    /// up to some 370 MB of matcher. Control: within the bytes, every one stays.
    #[test]
    fn the_redactors_kept_are_bounded_by_their_memory() {
        let value = SecretValue::new("a-workspace-secret-0123456789");
        let redactor = Arc::new(Redactor::new([("SECRET", &value)]));
        let weight = redactor.memory();
        assert!(weight > 0, "a redactor of a value weighs something");
        let now = Instant::now();
        let slot = |ago: u64| Slot {
            building: Arc::new(tokio::sync::Mutex::new(())),
            built: Some(Built {
                redactor: redactor.clone(),
                ..built(Some(1))
            }),
            used: now.checked_sub(Duration::from_secs(ago)).unwrap_or(now),
        };
        let (old, older, busy) = (WorkspaceId::new(), WorkspaceId::new(), WorkspaceId::new());
        let kept_within = |bytes: usize| {
            let mut slots = HashMap::new();
            slots.insert(old, slot(10));
            slots.insert(older, slot(20));
            let building = slot(30);
            let under_way = building.building.clone();
            slots.insert(busy, building);
            forget_within(&mut slots, now, bytes, None);
            drop(under_way);
            (
                slots.contains_key(&old),
                slots.contains_key(&older),
                slots.contains_key(&busy),
            )
        };
        assert_eq!(
            (kept_within(weight), kept_within(0), kept_within(2 * weight)),
            (
                (true, false, true),
                (false, false, true),
                (true, true, true)
            ),
            "(one redactor's bytes, none, control: two redactors')"
        );
    }

    /// Slots whose build is under way, never forgotten, take no room
    /// from the idle ones, however much they weigh: with nine busy at nine tenths of the bound,
    /// the two idle ones, within it, stay. Were the busy ones' bytes taken off the bound, just
    /// under it every idle redactor but the caller's would go, on every call, while they were
    /// rebuilt. With the busy ones
    /// past the bound, the idle ones past it go: they are bounded on their own.
    #[test]
    fn busy_slots_however_heavy_leave_the_idle_ones_within_the_bound_in_place() {
        let value = SecretValue::new("a-workspace-secret-0123456789");
        let redactor = Arc::new(Redactor::new([("SECRET", &value)]));
        let weight = redactor.memory();
        let now = Instant::now();
        let slot = |ago: u64| Slot {
            building: Arc::new(tokio::sync::Mutex::new(())),
            built: Some(Built {
                redactor: redactor.clone(),
                ..built(Some(1))
            }),
            used: now.checked_sub(Duration::from_secs(ago)).unwrap_or(now),
        };
        let idle = [WorkspaceId::new(), WorkspaceId::new()];
        let idle_left = |busy: u64, bytes: usize| {
            let mut slots = HashMap::new();
            let mut under_way = Vec::new();
            for ago in 0..busy {
                let building = slot(30 + ago);
                under_way.push(building.building.clone());
                slots.insert(WorkspaceId::new(), building);
            }
            slots.insert(idle[0], slot(10));
            slots.insert(idle[1], slot(20));
            forget_within(&mut slots, now, bytes, None);
            drop(under_way);
            idle.iter().filter(|w| slots.contains_key(w)).count()
        };
        assert_eq!(
            (idle_left(9, 10 * weight), idle_left(2, weight)),
            (2, 1),
            "(nine busy at nine tenths of ten redactors' bytes; two busy past one redactor's)"
        );
    }

    /// The caller's own redactor, never what its call forgets, takes
    /// no room from the others: with room for one, the other idle one stays beside it. If it
    /// counted, a caller heavier than what was left would forget every other idle one at each call.
    #[test]
    fn a_callers_own_redactor_takes_no_room_from_the_others() {
        let value = SecretValue::new("a-workspace-secret-0123456789");
        let redactor = Arc::new(Redactor::new([("SECRET", &value)]));
        let weight = redactor.memory();
        let now = Instant::now();
        let slot = |ago: u64| Slot {
            building: Arc::new(tokio::sync::Mutex::new(())),
            built: Some(Built {
                redactor: redactor.clone(),
                ..built(Some(1))
            }),
            used: now.checked_sub(Duration::from_secs(ago)).unwrap_or(now),
        };
        let (asking, other) = (WorkspaceId::new(), WorkspaceId::new());
        let mut slots = HashMap::new();
        slots.insert(asking, slot(30));
        slots.insert(other, slot(10));
        let found = kept_within(
            &mut slots,
            asking,
            (Some(1), (None, None)),
            false,
            now,
            weight,
        );
        assert_eq!(
            (found.is_ok(), slots.contains_key(&other)),
            (true, true),
            "(its own redactor read, the other kept)"
        );
    }

    /// A build that lands counts as used then, so it is not the first
    /// the bound forgets. Were its last use the call that began it, older than the idle ones used
    /// meanwhile, the redactor just built would go first.
    #[test]
    fn a_build_that_lands_counts_as_used_now() {
        let value = SecretValue::new("a-workspace-secret-0123456789");
        let redactor = Arc::new(Redactor::new([("SECRET", &value)]));
        let weight = redactor.memory();
        let now = Instant::now();
        let ago = |secs: u64| now.checked_sub(Duration::from_secs(secs)).unwrap_or(now);
        let (landing, other) = (WorkspaceId::new(), WorkspaceId::new());
        let mut slots = HashMap::new();
        slots.insert(
            landing,
            Slot {
                building: Arc::new(tokio::sync::Mutex::new(())),
                built: None,
                used: ago(30),
            },
        );
        slots.insert(
            other,
            Slot {
                building: Arc::new(tokio::sync::Mutex::new(())),
                built: Some(Built {
                    redactor: redactor.clone(),
                    ..built(Some(1))
                }),
                used: ago(10),
            },
        );
        let landed = Built {
            redactor: redactor.clone(),
            ..built(Some(1))
        };
        land(&mut slots, landing, landed, now);
        forget_within(&mut slots, now, weight, None);
        assert_eq!(
            (slots.contains_key(&landing), slots.contains_key(&other)),
            (true, false),
            "(the build just landed, the one used before it)"
        );
    }

    /// A build whose task stopped (here, a panic that quotes the
    /// value it was handling) gives an error that says it panicked, and not the panic's message,
    /// since the error is logged, never the task's error whole. Control: the
    /// task's error written out holds the value.
    #[tokio::test]
    async fn a_build_that_stopped_errs_without_its_panic() {
        const VALUE: &str = "a-secret-value-0123456789";
        let stopped =
            tokio::task::spawn_blocking(|| -> u8 { panic!("byte index 3 is out of `{VALUE}`") })
                .await;
        let Err(stopped) = stopped else {
            panic!("the task ended")
        };
        let error = build_stopped("the workspace's secret values", &stopped).to_string();
        assert_eq!(
            (
                error.contains(VALUE),
                error.contains("it panicked"),
                stopped.to_string().contains(VALUE)
            ),
            (false, true, true),
            "(the error: the value, that it panicked; control: the task's error written out)"
        );
    }

    /// A slot whose build ends during a call (its task lets go of its
    /// build lock after the cache's) is neither forgotten by that call nor taken off a weight it
    /// was not in. Here its build ends between the snapshot of what may go and the forgetting; it
    /// is the oldest and the heaviest. Were the weight summed over the slots idle at first and the
    /// one to go chosen among those idle at each turn, it would go, and its bytes would come off
    /// a weight that never held them: `attempt to subtract with overflow` where overflow is
    /// checked, and a weight wrapped past every bound where it is not.
    #[test]
    fn a_slot_whose_build_ends_during_a_call_is_neither_forgotten_nor_uncounted() {
        let light_value = SecretValue::new("a-workspace-secret-0123456789");
        let light = Arc::new(Redactor::new([("SECRET", &light_value)]));
        let heavy_values: Vec<(String, SecretValue)> = (0..50)
            .map(|n| {
                let value = SecretValue::new(format!("heavy-secret-{n:04}-0123456789"));
                (format!("H{n}"), value)
            })
            .collect();
        let heavy = Arc::new(Redactor::new(
            heavy_values
                .iter()
                .map(|(name, value)| (name.as_str(), value)),
        ));
        assert!(
            heavy.memory() > light.memory(),
            "the one under way is the heavier"
        );
        let now = Instant::now();
        let slot = |redactor: &Arc<Redactor>, ago: u64| Slot {
            building: Arc::new(tokio::sync::Mutex::new(())),
            built: Some(Built {
                redactor: redactor.clone(),
                ..built(Some(1))
            }),
            used: now.checked_sub(Duration::from_secs(ago)).unwrap_or(now),
        };
        let (ending, other) = (WorkspaceId::new(), WorkspaceId::new());
        let mut slots = HashMap::new();
        let under_way = slot(&heavy, 60);
        let its_build = under_way.building.clone();
        slots.insert(ending, under_way);
        slots.insert(other, slot(&light, 10));
        let found = forgettable(&slots, None);
        drop(its_build);
        forget_from(&mut slots, found, 0);
        assert_eq!(
            (slots.contains_key(&ending), slots.contains_key(&other)),
            (true, false),
            "(the slot whose build ended during the call, the idle one)"
        );
    }

    /// A call never forgets the redactor it is about to read, though it
    /// was used longest ago and the bound leaves room for none: a call that forgot first and read
    /// after would build its redactor again. The other idle one goes.
    #[test]
    fn a_call_never_forgets_its_own_redactor() {
        let value = SecretValue::new("a-workspace-secret-0123456789");
        let redactor = Arc::new(Redactor::new([("SECRET", &value)]));
        let now = Instant::now();
        let slot = |ago: u64| Slot {
            building: Arc::new(tokio::sync::Mutex::new(())),
            built: Some(Built {
                redactor: redactor.clone(),
                ..built(Some(1))
            }),
            used: now.checked_sub(Duration::from_secs(ago)).unwrap_or(now),
        };
        let (asking, other) = (WorkspaceId::new(), WorkspaceId::new());
        let mut slots = HashMap::new();
        slots.insert(asking, slot(30));
        slots.insert(other, slot(10));
        let found = kept_within(&mut slots, asking, (Some(1), (None, None)), false, now, 0);
        assert_eq!(
            (found.is_ok(), slots.contains_key(&other)),
            (true, false),
            "(its own redactor read, the other forgotten)"
        );
    }

    /// A redactor holds while the generation it was built at is still the workspace's, fresh or
    /// not; once the number moves it does not (control: without a generation, it holds while
    /// young and not asked to be fresh).
    #[test]
    fn a_redactor_holds_until_the_generation_moves() {
        let at_three = built(Some(3));
        assert!(at_three.holds(Some(3), false));
        assert!(
            at_three.holds(Some(3), true),
            "fresh changes nothing when the number is known"
        );
        assert!(!at_three.holds(Some(4), false));
        assert!(!at_three.holds(None, true));
        let unknown = built(None);
        assert!(unknown.holds(None, false));
        assert!(!unknown.holds(None, true));
        let old = Built {
            at: Instant::now()
                .checked_sub(FILTER_TTL)
                .unwrap_or_else(Instant::now),
            ..built(None)
        };
        assert!(!old.holds(None, false));
    }

    /// A kept redactor reaches back only as far as it read. A replay or a child run that
    /// starts later counts from the start of the oldest run above it, which may be long before,
    /// so a redactor built before it started, which read nothing retired that early, is built again
    /// (held anyway, the test would say `held where it should not: [(None, Some(…)), (Some(…),
    /// Some(…))]`, the two that reach less far). Controls: one that reaches as far or farther
    /// holds; with no such run going, any holds. What the build read counts (`read_since`, less
    /// [`SKEW`]), not the reach it was asked for, so one that read from later than the reach asked
    /// (a run ended during its build), or from the reach itself without `SKEW`, is built
    /// again.
    #[test]
    fn a_redactor_that_does_not_reach_back_to_the_oldest_run_above_one_going_is_built_again() {
        let now = Instant::now();
        let at = time::OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000);
        let day = time::Duration::days(1);
        let workspace = WorkspaceId::new();
        let mut wrong = Vec::new();
        for (read_since, asked, holds) in [
            (None, Some(at), false),
            (Some(at - SKEW), Some(at - day), false),
            (Some(at - day), Some(at), true),
            (Some(at - SKEW), Some(at), true),
            (Some(at + day), Some(at), false),
            (Some(at), Some(at), false),
            (None, None, true),
            (Some(at), None, true),
        ] {
            let mut slots = HashMap::new();
            slots.insert(
                workspace,
                Slot {
                    building: Arc::new(tokio::sync::Mutex::new(())),
                    built: Some(Built {
                        read_since,
                        ..built(Some(1))
                    }),
                    used: now,
                },
            );
            if kept(&mut slots, workspace, (Some(1), (asked, None)), false, now).is_ok() != holds {
                wrong.push((read_since, asked));
            }
        }
        assert!(wrong.is_empty(), "held where it should not: {wrong:?}");
    }

    /// Every value retired since a replay's oldest run began is still recorded while the
    /// replay goes. A replay starts within seven days of that start
    /// ([`crate::runs::REPLAY_WITHIN`]), its program ends at most eight days after it starts
    /// ([`crate::run::HARD_DEADLINE`]), and its filter reads from a minute before ([`SKEW`]):
    /// under [`RETIRED_KEPT`] by almost a day (with eight days kept, the test would say
    /// `15d1m reached, 8d kept`).
    #[test]
    fn retired_values_are_kept_while_a_replay_may_go() {
        let reach = crate::runs::REPLAY_WITHIN
            + time::Duration::try_from(crate::run::HARD_DEADLINE).unwrap()
            + SKEW;
        let kept = time::Duration::try_from(RETIRED_KEPT).unwrap();
        assert!(reach < kept, "{reach} reached, {kept} kept");
        assert!(
            kept - reach > time::Duration::hours(23),
            "{reach} reached, {kept} kept: almost a day to spare"
        );
    }
}
