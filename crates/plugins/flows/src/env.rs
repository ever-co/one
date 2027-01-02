//! What a running step may ask of the engine ([`RunEnv`], the `StepEnv` of spec 082 plan §5), and
//! how its log lines are kept: redacted with H09's redactor, at most 256 KiB per step attempt.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ever_one_core::{AccountId, OneError, Principal, WorkspaceId};
use ever_one_deploy_api::workload::{SecretAddress, SecretPiece};
use ever_one_flow_api::{KeyedProgram, ProgramState, StepEnv, Target};
use ever_one_plugin_api::{ActionContext, invoke};
use ever_one_programs::{ProgramId, ProgramView, Request};
use ever_one_secrets_api::SecretValue;
use ever_one_secrets_api::config::{ConfigResolver, ResolveRequest, held_secrets};
use ever_one_secrets_api::redact::{
    Budget, MATCHES, Redactor, Room, Unbuilt, key_block_line, past_matches, unfiltered,
};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::Deps;
use crate::runs::{self, RunRow, VersionRow};
use crate::store::pg;

/// The most log bytes one step attempt keeps.
pub(crate) const LOG_CAP: usize = 256 * 1024;
/// The line written once when the cap is reached.
pub(crate) const TRUNCATED: &str = "[truncated]";

/// A line a step logged: once it is filtered, only what comes from its first `cut` bytes, at
/// most `cut` bytes, when it asked (`StepEnv::log_cut`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogLine {
    pub(crate) text: String,
    pub(crate) cut: Option<usize>,
}

impl From<&str> for LogLine {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            cut: None,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One step's view of the engine: actions as `Principal::Workflow` (the saver's rights, never
/// more), programs, log lines and events gathered for the step's transaction.
pub(crate) struct RunEnv {
    deps: Deps,
    workspace: WorkspaceId,
    /// The keys of this step's own attempts start with this (`<run>:<step>:`).
    keys: Option<String>,
    principal: Principal,
    saver: AccountId,
    now: OffsetDateTime,
    logs: Mutex<Vec<LogLine>>,
    events: Mutex<Vec<(String, Value)>>,
}

impl RunEnv {
    /// The environment of `step` of `run` (pinned at `version`).
    pub(crate) fn new(
        deps: Deps,
        run: &RunRow,
        version: &VersionRow,
        step: Option<String>,
        now: OffsetDateTime,
    ) -> Self {
        Self {
            deps,
            workspace: run.workspace,
            keys: step.as_ref().map(|step| format!("{}:{step}:", run.id)),
            principal: runs::principal(run, version, step),
            saver: version.saved_by,
            now,
            logs: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
        }
    }

    /// The log lines gathered so far (and forgets them).
    pub(crate) fn take_logs(&self) -> Vec<LogLine> {
        std::mem::take(&mut *lock(&self.logs))
    }

    /// The events gathered so far (and forgets them).
    pub(crate) fn take_events(&self) -> Vec<(String, Value)> {
        std::mem::take(&mut *lock(&self.events))
    }
}

/// A program as a step sees it: its status, a success's outcome, or why it failed or was
/// canceled; never its state.
fn state_of(view: ProgramView) -> ProgramState {
    let status = view.status.as_str().to_owned();
    let (outcome, reason) = match status.as_str() {
        "succeeded" => (view.outcome, None),
        "failed" | "canceled" => (
            None,
            view.outcome
                .map(|o| o.as_str().map_or_else(|| o.to_string(), str::to_owned))
                .or(view.last_error),
        ),
        _ => (None, None),
    };
    ProgramState {
        status,
        outcome,
        reason,
    }
}

#[async_trait]
impl StepEnv for RunEnv {
    async fn invoke(&self, action: &str, input: Value) -> Result<Value, OneError> {
        let cx = ActionContext {
            principal: self.principal.clone(),
            workspace: self.workspace,
        };
        invoke(&self.deps.actions, &self.deps.tenancy, &cx, action, input).await
    }

    async fn program(&self, id: &str) -> Result<Option<ProgramState>, OneError> {
        let id = ProgramId::parse(id)?;
        let mut conn = self.deps.pool.acquire().await.map_err(pg)?;
        let Some(view) = self.deps.starter.get(&mut conn, &id).await? else {
            return Ok(None);
        };
        if view.workspace_id.as_deref() != Some(self.workspace.to_string().as_str()) {
            return Ok(None);
        }
        Ok(Some(state_of(view)))
    }

    /// Scoped three ways: the key must be one of this step's own attempts (a kind never
    /// asks about another step's or another run's work), the program must be in the run's
    /// workspace, and it must have been started under the run's own keys (the engine keeps whose
    /// key it was: this run's, never a person's who sent the same text as a key).
    async fn program_by_key(&self, key: &str) -> Result<KeyedProgram, OneError> {
        if !self.keys.as_deref().is_some_and(|own| key.starts_with(own)) {
            return Ok(KeyedProgram::None);
        }
        let mut conn = self.deps.pool.acquire().await.map_err(pg)?;
        let found = self
            .deps
            .starter
            .by_request(
                &mut conn,
                self.workspace,
                Request {
                    key,
                    by: &self.principal,
                },
            )
            .await?;
        Ok(match found {
            None => KeyedProgram::None,
            Some(view) => KeyedProgram::Found {
                id: view.id.to_string(),
                state: state_of(view),
            },
        })
    }

    /// The run's own: in its workspace and started under this run's request
    /// key (the engine records whose key it was: this run's, whichever of its steps asked). A
    /// program under no key never is, whoever started it: a pipeline's, another
    /// run's of the same saver and the saver's own by hand all look like one an action started for
    /// this run without its key, and a program the engine cannot tell is never signalled.
    async fn started_here(&self, id: &str) -> Result<bool, OneError> {
        let id = ProgramId::parse(id)?;
        let mut conn = self.deps.pool.acquire().await.map_err(pg)?;
        let Some(view) = self.deps.starter.get(&mut conn, &id).await? else {
            return Ok(false);
        };
        if view.workspace_id.as_deref() != Some(self.workspace.to_string().as_str()) {
            return Ok(false);
        }
        let ours = Request {
            key: "",
            by: &self.principal,
        }
        .requester();
        Ok(ours.is_some() && self.deps.starter.requester_of(&mut conn, &id).await? == ours)
    }

    async fn signal(&self, id: &str, name: &str) -> Result<(), OneError> {
        let id = ProgramId::parse(id)?;
        if self.program(id.as_str()).await?.is_none() {
            return Err(OneError::not_found(format!("program {id}")));
        }
        let mut tx = self.deps.pool.begin().await.map_err(pg)?;
        self.deps.starter.signal(&mut tx, &id, name).await?;
        tx.commit().await.map_err(pg)
    }

    fn log(&self, line: &str) {
        lock(&self.logs).push(LogLine::from(line));
    }

    /// Kept whole until it is filtered, then cut where the line is cut.
    fn log_cut(&self, line: &str, max: usize) {
        lock(&self.logs).push(LogLine {
            text: line.to_owned(),
            cut: Some(max),
        });
    }

    fn now(&self) -> OffsetDateTime {
        self.now
    }

    fn workspace(&self) -> WorkspaceId {
        self.workspace
    }

    fn saver(&self) -> Option<AccountId> {
        Some(self.saver)
    }

    fn emit(&self, event_type: &str, data: Value) {
        lock(&self.events).push((event_type.to_owned(), data));
    }
}

/// How long a filter of the resources a step acts on is reused before their secret values are
/// read again. The workspace's own values are kept apart, as long as they still hold
/// ([`crate::values`]).
pub(crate) const FILTER_TTL: Duration = Duration::from_secs(60);
/// How long ago what a filter holds may have been read, at most, for it to be served: its age
/// counts from when it landed ([`FILTER_TTL`]), and a read that took long is not served for a whole
/// [`FILTER_TTL`] after. [`FILTER_TTL`] and twice the deadline: a build waits for room no longer
/// than its use's deadline, so one that waited is still served.
const READ_AGE: Duration =
    Duration::from_secs(FILTER_TTL.as_secs() + 2 * crate::values::DEADLINE.as_secs());
/// The most filters kept at once (one per running step attempt).
const FILTER_CACHE: usize = 256;
/// The most memory the resources' parts kept take together: past it
/// the part read longest ago goes, as past [`FILTER_CACHE`] parts, whatever its age (by its last
/// read, not by when it landed). About one and a half parts at [`Budget::DEFAULT`] (some 370 MB of
/// matcher each); a part that went is built again at its next use, one build at a time for its key,
/// and that use is withheld, saying so, should the build miss its deadline. What this bounds is the
/// parts the cache keeps: one heavier than the bound alone is still kept, and a part that went
/// lives on in the uses that hold it and in a build that lands after its use left. The workspaces'
/// redactors are bounded apart ([`crate::values`]), and the builds going by the process's gate.
const FILTER_BYTES: usize = 512 << 20;

/// What a cache entry weighs ([`keep_at`]): the heap bytes it holds that nothing else counts.
trait Weighed {
    fn weight(&self) -> usize;
}

impl Weighed for Arc<LogFilter> {
    /// The resources' part only: the workspace's part is one redactor every filter of the
    /// workspace shares, kept and counted by [`crate::values`].
    fn weight(&self) -> usize {
        self.own.memory()
    }
}

impl Weighed for Arc<Vec<Target>> {
    /// A few ids: bounded by [`FILTER_CACHE`], not weighed.
    fn weight(&self) -> usize {
        0
    }
}
/// The line kept instead of a step's lines when its secret values cannot be read now.
pub(crate) const WITHHELD: &str =
    "[log lines withheld: the secret values this step could see could not be read to hide them]";

/// The reason kept instead of a step's error or a run's reason when the secret values it could
/// hold cannot be read now.
pub(crate) const REASON_WITHHELD: &str =
    "[reason withheld: the secret values this step could see could not be read to hide them]";

/// What a step shows people when its secret values cannot be read to hide them.
pub(crate) const TEXT_WITHHELD: &str =
    "[text withheld: the secret values this step could see could not be read to hide them]";

/// The event a step sends to tell people something (the notifications plugin's seam).
const NOTIFY: &str = "notify.requested";

/// How a step attempt's log lines are kept: redacted with the secret values the step could have
/// seen (the workspace's own, and those of the resources it acts on), then scrubbed of credential
/// shapes; or withheld when those values cannot be known, or were not built into a filter within
/// its bounds (fail closed, never kept in plain text).
pub(crate) struct LogFilter {
    /// The workspace's own secret values: one redactor every filter of the workspace shares
    /// ([`crate::values`]).
    workspace: Arc<Redactor>,
    /// The secret values of the resources the filter is for.
    own: Arc<Redactor>,
    /// The values cannot be read now, or were not built into a filter: nothing is kept in plain
    /// text.
    withheld: bool,
    /// Why the values were not built into a filter, when they were not (past the budget, or
    /// not within the deadline): the markers say so in place of "could not be read".
    why: Option<String>,
    /// The resources whose configuration does not resolve, which withhold this filter: only
    /// what may hold their values is withheld ([`Self::narrowed`]).
    broken: Vec<String>,
}

/// Whose values a filter's markers name when its workspace's part was not built.
const WORKSPACE: &str = "the workspace";
/// Whose values a filter's markers name when its resources' part was not built.
const RESOURCES: &str = "the resources the run acts on";

/// A redactor of no value.
fn none() -> Arc<Redactor> {
    Arc::new(Redactor::new(std::iter::empty::<(&str, &SecretValue)>()))
}

impl LogFilter {
    /// No secret values to hide (no configuration resolver is installed: no secret exists).
    pub(crate) fn plain() -> Self {
        Self {
            workspace: none(),
            own: none(),
            withheld: false,
            why: None,
            broken: Vec::new(),
        }
    }

    /// Lines are not kept: the values of the resources the run acts on were not built into a
    /// filter, for `why`, which the markers name.
    fn unbuilt(why: &Unbuilt) -> Self {
        Self {
            withheld: true,
            why: Some(why.of(RESOURCES)),
            ..Self::plain()
        }
    }

    /// Lines are not kept: their secret values cannot be read now.
    pub(crate) fn withheld() -> Self {
        Self {
            withheld: true,
            ..Self::plain()
        }
    }

    /// Hides `values` (by name) in every line.
    #[cfg(test)]
    pub(crate) fn redacting(values: &[(String, SecretValue)]) -> Self {
        Self::holding(values, &[], &[], Budget::DEFAULT, &Room::of("test"))
    }

    /// Hides `values` and `made` (by name) in every line, and `held`: the secrets that `made`,
    /// values made of text and secrets, hold ([`Redactor::with_pieces`]), built within `budget`:
    /// past it, the lines are withheld, saying so. Built within `room`'s owner's share of
    /// the process's matcher builds, waiting no longer than it allows.
    fn holding(
        values: &[(String, SecretValue)],
        made: &[(String, SecretValue)],
        held: &[(String, SecretValue)],
        budget: Budget,
        room: &Room,
    ) -> Self {
        let own = Redactor::within_for(
            room,
            values.iter().map(|(name, value)| (name.as_str(), value)),
            made.iter().map(|(name, value)| (name.as_str(), value)),
            held.iter().map(|(name, value)| (name.as_str(), value)),
            budget,
        );
        let why = own.unbuilt().map(|why| why.of(RESOURCES));
        Self {
            own: Arc::new(own),
            withheld: why.is_some(),
            why,
            ..Self::plain()
        }
    }

    /// This filter, with `workspace`'s values hidden too; withheld, saying why, when they were not
    /// built into a filter.
    fn with_workspace(&self, workspace: Arc<Redactor>) -> Self {
        let why = self
            .why
            .clone()
            .or_else(|| workspace.unbuilt().map(|why| why.of(WORKSPACE)));
        Self {
            withheld: self.withheld || why.is_some(),
            why,
            workspace,
            own: self.own.clone(),
            broken: self.broken.clone(),
        }
    }

    /// The line kept in place of its lines when they are withheld: why, when the values were not
    /// built into a filter, else that they cannot be read now.
    fn lines_marker(&self) -> String {
        self.why.as_ref().map_or_else(
            || WITHHELD.to_owned(),
            |why| format!("[log lines withheld: {why}]"),
        )
    }

    /// What is kept in place of a reason when it is withheld ([`Self::lines_marker`]).
    fn reason_marker(&self) -> String {
        self.why.as_ref().map_or_else(
            || REASON_WITHHELD.to_owned(),
            |why| format!("[reason withheld: {why}]"),
        )
    }

    /// What is shown in place of a text when it is withheld ([`Self::lines_marker`]).
    fn text_marker(&self) -> String {
        self.why.as_ref().map_or_else(
            || TEXT_WITHHELD.to_owned(),
            |why| format!("[text withheld: {why}]"),
        )
    }

    /// Whether nothing is kept in plain text: the values cannot be read now.
    pub(crate) fn is_withheld(&self) -> bool {
        self.withheld
    }

    /// Whether its values were not built into a filter, past its budget or its deadline,
    /// rather than could not be read now.
    pub(crate) fn is_unbuilt(&self) -> bool {
        self.why.is_some()
    }

    /// The resources whose configuration does not resolve, which withhold this filter.
    pub(crate) fn broken(&self) -> &[String] {
        &self.broken
    }

    /// This filter for what may hold the values of the resources in `related` only: when none of
    /// them is broken, the values of the others that read are hidden and nothing is withheld;
    /// otherwise it stays withheld, and so it does when the values were not built into a filter.
    pub(crate) fn narrowed(self: &Arc<Self>, related: &BTreeSet<String>) -> Arc<Self> {
        if self.why.is_some()
            || self.broken.is_empty()
            || self.broken.iter().any(|id| related.contains(id))
        {
            return self.clone();
        }
        Arc::new(Self {
            workspace: self.workspace.clone(),
            own: self.own.clone(),
            withheld: false,
            why: None,
            broken: Vec::new(),
        })
    }

    /// `line` filtered: [`Self::apply_cut`] with no cut, so the two never part.
    fn apply(&self, line: &str) -> String {
        self.apply_cut(line, usize::MAX)
    }

    /// `line` filtered, keeping only what comes from `line[..max]`, at most `max` bytes (cut where
    /// the line as logged is cut, not where its filtered form is, so a value hidden ahead of the
    /// cut pulls in nothing past it).
    fn apply_cut(&self, line: &str, max: usize) -> String {
        self.workspace.filter_cut(&self.own, line, max)
    }

    /// [`Self::apply_cut`], counting the matches it looks through off `left`, which the lines of
    /// one write share: `None` once `left` runs out.
    fn apply_cut_within(&self, line: &str, max: usize, left: &mut usize) -> Option<String> {
        self.workspace.filter_cut_within(&self.own, line, max, left)
    }

    /// A step's error, a run's reason, or a followed program's failure text as it may be stored
    /// and shown: filtered as a log line is; withheld, saying why, when the values cannot be
    /// known.
    pub(crate) fn reason(&self, text: &str) -> String {
        if self.withheld {
            self.reason_marker()
        } else {
            self.apply(text)
        }
    }

    /// A step attempt's outputs as people see them on the run view: every text in them filtered as
    /// a log line is; withheld, saying why, when the values cannot be known. What the step handed
    /// on, which a later step reads, is never filtered.
    pub(crate) fn outputs(&self, outputs: &Map<String, Value>) -> Value {
        if self.withheld {
            return json!({ "_withheld": self.text_marker() });
        }
        let mut shown = Value::Object(outputs.clone());
        self.texts(&mut shown);
        shown
    }

    fn texts(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.apply(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.texts(item)),
            Value::Object(fields) => fields.values_mut().for_each(|field| self.texts(field)),
            _ => {}
        }
    }

    /// An event a step emits, as it may be sent to people: the title, body and link of a
    /// `notify.requested` filtered as a log line is (withheld, saying why, when the values cannot
    /// be known; a link then goes); other events as they are.
    pub(crate) fn event(&self, kind: &str, mut data: Value) -> Value {
        if kind != NOTIFY {
            return data;
        }
        for field in ["title", "body", "href"] {
            let Some(slot) = data.get_mut(field) else {
                continue;
            };
            let Value::String(text) = slot else {
                continue;
            };
            *slot = match (self.withheld, field) {
                (true, "href") => Value::Null,
                (true, _) => Value::String(self.text_marker()),
                (false, _) => Value::String(self.apply(text)),
            };
        }
        data
    }
}

/// The filters of the resources running steps act on, each for [`FILTER_TTL`]: a step that is
/// polled every few seconds does not read its secrets every time. Beside them, the targets a
/// run's filter knows the resources of, by run and settled steps, for as long: a poll whose filter
/// is cached reads no run row, version or outputs to find its key. And each workspace's own values,
/// as long as they hold.
#[derive(Clone, Default)]
pub(crate) struct FilterCache {
    inner: Arc<Mutex<Timed<Arc<LogFilter>>>>,
    values: crate::values::WorkspaceValues,
    targets: Arc<Mutex<Timed<Arc<Vec<Target>>>>>,
    /// The queries finding runs' targets have made (a cached poll makes none).
    target_queries: Arc<AtomicU64>,
    /// The steps' outputs those queries have read, a row for each step of a run.
    target_outputs: Arc<AtomicU64>,
    /// The builds of resources' parts going on now.
    going: Arc<AtomicU64>,
    /// The lock each key's resources' part takes while it is built: one build at a time for a
    /// key, as each workspace's values have.
    building: Arc<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

/// One build of a resources' part going on, counted while it lives.
struct Going(Arc<AtomicU64>);

impl Going {
    fn new(count: &Arc<AtomicU64>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count.clone())
    }
}

impl Drop for Going {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// What a cache keeps under a key: the value, when what it holds was read (which of two builds
/// of a key is the later, [`keep_at`]), when it landed in the cache, from which its age counts
/// ([`FILTER_TTL`]), and when it was last served or landed, by which
/// the cache chooses what goes past its bounds.
struct Kept<T> {
    read: Instant,
    landed: Instant,
    used: Instant,
    value: T,
}

impl<T> Kept<T> {
    /// Whether it may be served: it landed less than [`FILTER_TTL`] ago, and what it holds was
    /// read less than [`READ_AGE`] ago.
    fn served(&self) -> bool {
        self.landed.elapsed() < FILTER_TTL && self.read.elapsed() < READ_AGE
    }
}

/// Values by key ([`Kept`]).
type Timed<T> = BTreeMap<String, Kept<T>>;

/// The value of `key` in `cache`, if it may be served ([`Kept::served`]); serving it counts as
/// its use ([`Kept::used`]).
fn fresh_in<T: Clone>(cache: &Mutex<Timed<T>>, key: &str) -> Option<T> {
    let mut cache = lock(cache);
    let kept = cache.get_mut(key).filter(|kept| kept.served())?;
    kept.used = Instant::now();
    Some(kept.value.clone())
}

/// Keeps `value` under `key` in `cache`, forgetting what is older than [`FILTER_TTL`] and, past
/// [`FILTER_CACHE`] values or [`FILTER_BYTES`] of them, the oldest.
fn keep_in<T: Weighed>(cache: &Mutex<Timed<T>>, key: &str, value: T) {
    keep_at(cache, key, value, Instant::now());
}

/// [`keep_in`] for a `value` read from `read`; never in place of one read later (a build that lands
/// late may miss a value set between the two reads). Its age counts from now, as it lands, not from
/// its read (a build that waited for room in the process's matcher builds past [`FILTER_TTL`]
/// would land expired and be built again at once, so under load every build would be thrown
/// away). What it holds is served while it was read less than [`READ_AGE`] ago too
/// ([`Kept::served`]: a read that took minutes is not served for a whole minute after it lands).
fn keep_at<T: Weighed>(cache: &Mutex<Timed<T>>, key: &str, value: T, read: Instant) {
    keep_within(cache, key, value, read, FILTER_BYTES);
}

/// [`keep_at`] within `bytes` of what the values kept weigh ([`Weighed`]): past them, the values
/// used longest ago go until the rest and `value` fit (by their last use, not by when they landed,
/// so a part read every few seconds outlives a cold one that landed after it). `value` is kept even
/// when it alone weighs more: it is what the next use asks for.
fn keep_within<T: Weighed>(
    cache: &Mutex<Timed<T>>,
    key: &str,
    value: T,
    read: Instant,
    bytes: usize,
) {
    let mut cache = lock(cache);
    cache.retain(|_, kept| kept.served());
    if cache.get(key).is_some_and(|kept| kept.read > read) {
        return;
    }
    cache.remove(key);
    let mut weight = value.weight()
        + cache
            .values()
            .map(|kept| kept.value.weight())
            .sum::<usize>();
    while cache.len() >= FILTER_CACHE || (weight > bytes && !cache.is_empty()) {
        let Some((oldest, gone)) = cache
            .iter()
            .min_by_key(|(_, kept)| kept.used)
            .map(|(k, kept)| (k.clone(), kept.value.weight()))
        else {
            break;
        };
        cache.remove(&oldest);
        weight -= gone;
    }
    let now = Instant::now();
    cache.insert(
        key.to_owned(),
        Kept {
            read,
            landed: now,
            used: now,
            value,
        },
    );
}

impl FilterCache {
    /// Forgets every filter, every run's targets and every workspace's values (a new process
    /// starts with none).
    #[cfg(feature = "harness")]
    pub(crate) fn clear(&self) {
        lock(&self.inner).clear();
        lock(&self.targets).clear();
        self.values.clear();
    }

    /// The pages of workspaces' secret values read so far (a redactor reused reads none).
    #[cfg(feature = "harness")]
    pub(crate) fn workspace_pages(&self) -> u64 {
        self.values.pages()
    }

    /// The redactor of `workspace`'s own values, as a step's filter gets it.
    #[cfg(feature = "harness")]
    pub(crate) async fn workspace_redactor(
        &self,
        config: &ConfigResolver,
        pool: &sqlx::PgPool,
        workspace: WorkspaceId,
        limits: crate::values::RedactLimits,
    ) -> Result<(), OneError> {
        let generation = config.workspace_secrets_generation(workspace).await?;
        self.values
            .redactor(config, pool, workspace, (generation, false), limits)
            .await
            .map(|_| ())
    }

    fn get(&self, key: &str) -> Option<Arc<LogFilter>> {
        fresh_in(&self.inner, key)
    }

    /// Keeps `filter`, whose build began `at`, under `key`, unless one whose build began later is
    /// kept there; its age counts from now ([`keep_at`]).
    fn put_built(&self, key: &str, filter: Arc<LogFilter>, at: Instant) {
        keep_at(&self.inner, key, filter, at);
    }

    /// Forgets the filter kept under `key` (one read before a fresh
    /// use asked, which that use left before it was built again).
    fn forget(&self, key: &str) {
        lock(&self.inner).remove(key);
    }

    /// The filter kept under `key` whose build began at `asked` or later (any, with `None`), if
    /// it may be served ([`Kept::served`]).
    fn since(&self, key: &str, asked: Option<Instant>) -> Option<Arc<LogFilter>> {
        lock(&self.inner)
            .get(key)
            .filter(|kept| kept.served() && asked.is_none_or(|asked| kept.read >= asked))
            .map(|kept| kept.value.clone())
    }

    /// The lock a build of `key`'s resources' part takes.
    fn gate(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.building)
            .entry(key.to_owned())
            .or_default()
            .clone()
    }

    /// Forgets `key`'s lock, `gate`, once no other build holds or waits for it.
    fn ungate(&self, key: &str, gate: &Arc<tokio::sync::Mutex<()>>) {
        let mut building = lock(&self.building);
        if Arc::strong_count(gate) <= 2 && building.get(key).is_some_and(|g| Arc::ptr_eq(g, gate)) {
            building.remove(key);
        }
    }

    /// The builds of resources' parts going on now.
    #[cfg(feature = "harness")]
    pub(crate) fn going(&self) -> u64 {
        self.going.load(Ordering::Relaxed)
    }

    /// The targets of a run's filter kept under `key`.
    pub(crate) fn targets(&self, key: &str) -> Option<Arc<Vec<Target>>> {
        fresh_in(&self.targets, key)
    }

    /// Keeps the targets of a run's filter under `key`.
    pub(crate) fn keep_targets(&self, key: &str, targets: Arc<Vec<Target>>) {
        keep_in(&self.targets, key, targets);
    }

    /// Counts `n` queries made to find a run's targets.
    pub(crate) fn queried(&self, n: u64) {
        self.target_queries.fetch_add(n, Ordering::Relaxed);
    }

    /// The queries made to find runs' targets so far.
    #[cfg(feature = "harness")]
    pub(crate) fn target_queries(&self) -> u64 {
        self.target_queries.load(Ordering::Relaxed)
    }

    /// Counts `n` steps' outputs read to find runs' targets, a row for each step of a run.
    pub(crate) fn outputs_read(&self, n: usize) {
        self.target_outputs
            .fetch_add(u64::try_from(n).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// The steps' outputs read to find runs' targets so far.
    #[cfg(feature = "harness")]
    pub(crate) fn target_outputs(&self) -> u64 {
        self.target_outputs.load(Ordering::Relaxed)
    }
}

/// The run's filter, for what a step shows people: its
/// outputs on the run view, a notification it sends, and its log lines, its error and
/// the run's reason, which may hold what another step or a run above handed on. The workspace's
/// secret values and those of every resource in `targets` (the run's steps' targets, as far as
/// they fill, and those of the runs above it), the resources' part cached under `key` and the
/// workspace's generation, so a variable changed since is read at the next use (it was kept a
/// minute whatever changed). `fresh` reads the resources' values again rather than reuse that
/// (after a kind started: a value it created or rotated is hidden too, also when the resolver
/// cannot tell its generation); the workspace's are read again whenever they no longer hold
/// ([`crate::values`]).
///
/// Never an error and never plain text: secret values that cannot be read now give a withheld
/// filter for this use only (not kept, the next use reads again), and the step goes on. A
/// resource whose configuration does not resolve withholds it too, naming the resource
/// ([`LogFilter::broken`]), so the caller may narrow it to what may hold its values.
pub(crate) async fn run_filter(
    deps: &Deps,
    workspace: WorkspaceId,
    targets: &[Target],
    key: &str,
    fresh: bool,
) -> Arc<LogFilter> {
    filter_of(deps, workspace, targets, key, fresh).await
}

async fn filter_of(
    deps: &Deps,
    workspace: WorkspaceId,
    targets: &[Target],
    key: &str,
    fresh: bool,
) -> Arc<LogFilter> {
    let Some(config) = deps.config.as_ref().filter(|c| c.is_installed()) else {
        return Arc::new(LogFilter::plain());
    };
    let generation = match config.workspace_secrets_generation(workspace).await {
        Ok(generation) => generation,
        Err(e) => {
            tracing::warn!(error = %e, "flows: the workspace's secret values cannot be read now; these log lines are withheld");
            return Arc::new(LogFilter::withheld());
        }
    };
    // The part's key, with no generation: whose budget a workspace is told of.
    let part = key;
    let key = match generation {
        Some(number) => format!("{part}@{number}"),
        None => part.to_owned(),
    };
    let limits = deps.redact;
    let own = match (!fresh).then(|| deps.filters.get(&key)).flatten() {
        Some(hit) => hit,
        // Read and built in a task of its own ([`PartBuild`]), kept when it ends.
        None => match tokio::time::timeout(
            limits.deadline,
            tokio::spawn(
                PartBuild {
                    config: config.clone(),
                    filters: deps.filters.clone(),
                    pool: deps.pool.clone(),
                    workspace,
                    targets: targets.to_vec(),
                    part: part.to_owned(),
                    key: key.clone(),
                    fresh,
                    asked: Instant::now(),
                    limits,
                }
                .run(),
            ),
        )
        .await
        {
            Ok(Ok(Ok(own))) => own,
            Ok(Ok(Err(e))) => {
                tracing::warn!(error = %e, "flows: a step's secret values cannot be read now; these log lines are withheld");
                return Arc::new(LogFilter::withheld());
            }
            Ok(Err(stopped)) => return part_stopped(&stopped),
            Err(_) => {
                tracing::warn!(deadline = ?limits.deadline, "flows: a step's secret values were not read and built in time; these log lines are withheld");
                return Arc::new(LogFilter::unbuilt(&Unbuilt::Deadline(limits.deadline)));
            }
        },
    };
    if own.withheld && own.broken.is_empty() {
        return own;
    }
    match deps
        .filters
        .values
        .redactor(config, &deps.pool, workspace, (generation, fresh), limits)
        .await
    {
        Ok(shared) => Arc::new(own.with_workspace(shared)),
        Err(e) => {
            tracing::warn!(error = %e, "flows: the workspace's secret values cannot be read now; these log lines are withheld");
            Arc::new(LogFilter::withheld())
        }
    }
}

/// The filter of a use whose part's build stopped before it was done: every line withheld, and a
/// warning that says whether the build panicked, never the task's error written out, which carries
/// the panic's message, and a panic while patterns are made from a value can quote it.
fn part_stopped(stopped: &tokio::task::JoinError) -> Arc<LogFilter> {
    tracing::warn!(
        panicked = stopped.is_panic(),
        "flows: a step's secret values were not built; these log lines are withheld"
    );
    Arc::new(LogFilter::withheld())
}

/// One build of a key's resources' part, in a task of its own: past its use's deadline that use
/// is withheld, saying so, and a later one finds the build kept. One build at a time for a
/// key.
struct PartBuild {
    config: ConfigResolver,
    filters: FilterCache,
    pool: sqlx::PgPool,
    workspace: WorkspaceId,
    targets: Vec<Target>,
    /// The part's key with no generation (its resources): whose budget the workspace is told of.
    part: String,
    /// The part's key and the workspace's generation: where the build is kept.
    key: String,
    fresh: bool,
    /// When its use was asked: its deadline and, when fresh, the builds it may take count from it.
    asked: Instant,
    limits: crate::values::RedactLimits,
}

impl PartBuild {
    async fn run(self) -> Result<Arc<LogFilter>, OneError> {
        let _going = Going::new(&self.filters.going);
        let gate = self.filters.gate(&self.key);
        let built = {
            let _one_at_a_time = gate.lock().await;
            self.under_its_lock().await
        };
        self.filters.ungate(&self.key, &gate);
        built
    }

    /// A use that waited for another's build takes it, when it began after a fresh use was asked;
    /// else this one reads and builds, and keeps what it built.
    async fn under_its_lock(&self) -> Result<Arc<LogFilter>, OneError> {
        let limits = self.limits;
        if let Some(kept) = self
            .filters
            .since(&self.key, self.fresh.then_some(self.asked))
        {
            return Ok(kept);
        }
        // Its use has left, withheld at its deadline, and nobody else waits for this: reading the
        // backend again is a cost for nothing, and the next use reads. What a fresh one leaves
        // under the key was read before it asked (or `since` had found it), so it is forgotten: a
        // later use, fresh or not, reads values read after the fresh one asked, as it would have
        // taken this build.
        if self.asked.elapsed() >= limits.deadline {
            if self.fresh {
                self.filters.forget(&self.key);
            }
            return Ok(Arc::new(LogFilter::unbuilt(&Unbuilt::Deadline(
                limits.deadline,
            ))));
        }
        let at = Instant::now();
        // Its wait for room in the process's matcher builds ends with this use's deadline, within
        // the workspace's share.
        let room = Room::until(
            self.workspace.to_string(),
            self.asked.checked_add(limits.deadline).unwrap_or(at),
            limits.deadline,
        );
        let own = Arc::new(
            resources_filter(
                &self.config,
                self.workspace,
                &self.targets,
                limits.budget,
                room,
            )
            .await?,
        );
        // One that found no room in time is not kept: the next use tries again.
        if !matches!(own.own.unbuilt(), Some(Unbuilt::Deadline(_))) {
            self.filters.put_built(&self.key, own.clone(), at);
        }
        // Told by the part's key and naming its resources, sorted, whatever order and other
        // targets a run lists.
        if self.filters.values.told.changed(
            &self.workspace.to_string(),
            &self.part,
            own.own.unbuilt(),
        ) && let Some(why) = own.own.unbuilt()
        {
            let resources: BTreeSet<&str> = self
                .targets
                .iter()
                .filter_map(|target| match target {
                    Target::Resource(id) => Some(id.as_str()),
                    _ => None,
                })
                .collect();
            let resources: Vec<&str> = resources.into_iter().collect();
            crate::values::tell_past_budget(
                &self.pool,
                self.workspace,
                "resources",
                why,
                &resources,
            )
            .await;
        }
        Ok(own)
    }
}

/// A failure that may pass: the backend or the database cannot be reached now.
fn transient(e: &OneError) -> bool {
    matches!(e, OneError::Upstream { .. } | OneError::TooMany(_))
}

/// The filter of the secret values of the resources in `targets`, or why they cannot be read now
/// (a [`transient`] failure). Each secret is read once, however many values hold it
/// ([`put_together`]); one refused for good is left out with a warning, with the values that
/// hold it, the others still hidden. A configuration that does not resolve withholds the
/// lines and is named in [`LogFilter::broken`], the other resources' values still read. The
/// workspace's own values are added where it is used ([`crate::values`]), with no limit on the
/// pages read. Built within `budget`, off the runtime's threads: past it, the lines are withheld,
/// saying so. Built within `room`: the workspace's share of the process's matcher builds, waiting
/// no longer than the use's deadline.
async fn resources_filter(
    config: &ConfigResolver,
    workspace: WorkspaceId,
    targets: &[Target],
    budget: Budget,
    room: Room,
) -> Result<LogFilter, OneError> {
    let mut values = Vec::new();
    let mut made = Vec::new();
    let mut held = Vec::new();
    let mut broken = Vec::new();
    let mut read = BTreeMap::new();
    let mut holds = BTreeSet::new();
    for target in targets {
        let Target::Resource(resource) = target else {
            continue;
        };
        match config
            .resolve(&ResolveRequest::runtime(workspace, resource.clone()))
            .await
        {
            Ok(resolved) => {
                let secret = resolved
                    .env
                    .iter()
                    .filter(|v| v.is_secret())
                    .map(|v| (&v.name, &v.secret))
                    .chain(
                        resolved
                            .files
                            .iter()
                            .filter(|f| !f.secret.is_empty())
                            .map(|f| (&f.name, &f.secret)),
                    );
                // A value made of text and secrets (a variable that references one, a plain
                // file with `render: true`) may hold up to 1 MiB, past what a step reads beyond a
                // cut (`CUT_MARGIN`), so a line may hold only its head, which matches no pattern:
                // each secret it holds is hidden on its own too, within its backend's limit, and
                // in the base64 of the value
                // holding it, wherever it sits in it. The value itself is not
                // looked for at every place in a longer base64: it holds no secret byte its
                // secrets do not, and they are, each but at most two bytes at each end. It is put
                // together only when each of its secrets was read, and each one read is held.
                for (name, pieces) in secret {
                    if let Some(value) =
                        put_together(config, workspace, name, pieces, &mut read).await?
                    {
                        if held_secrets(pieces).is_empty() {
                            values.push((name.clone(), value));
                        } else {
                            made.push((name.clone(), value));
                        }
                    }
                    for piece in held_secrets(pieces) {
                        if let [SecretPiece::Secret(address)] = piece
                            && holds.insert(address.clone())
                            && let Some(value) =
                                put_together(config, workspace, name, piece, &mut read).await?
                        {
                            held.push((name.clone(), value));
                        }
                    }
                }
            }
            // The resource is gone: it has no secrets left to show.
            Err(OneError::NotFound(_)) => {}
            Err(e) if transient(&e) => return Err(e),
            Err(e) => {
                tracing::warn!(resource = %resource, error = %e, "flows: a step's configuration does not resolve; the lines that may hold its values are withheld");
                broken.push(resource.clone());
            }
        }
    }
    let filter = tokio::task::spawn_blocking(move || {
        LogFilter::holding(&values, &made, &held, budget, &room)
    })
    .await
    .map_err(|stopped| crate::values::build_stopped("a step's secret values", &stopped))?;
    Ok(if broken.is_empty() {
        filter
    } else {
        LogFilter {
            withheld: true,
            broken,
            ..filter
        }
    })
}

/// The value `pieces` stand for, each secret in them read once for a filter (`read`, by address:
/// a secret that several values hold is not read inside each and again on its own for each). A
/// value is its pieces in order, each text as it is and each
/// secret's value, so it is put together here from what was read. `None` when a secret in it has
/// no value yet, or is refused for good: that one is left out with a warning naming the first
/// variable that holds it, the others still hidden.
///
/// # Errors
/// A backend that cannot be reached now (a [`transient`] failure).
async fn put_together(
    config: &ConfigResolver,
    workspace: WorkspaceId,
    name: &str,
    pieces: &[SecretPiece],
    read: &mut BTreeMap<SecretAddress, Option<SecretValue>>,
) -> Result<Option<SecretValue>, OneError> {
    let mut value = String::new();
    for piece in pieces {
        let address = match piece {
            SecretPiece::Text(text) => {
                value.push_str(text);
                continue;
            }
            SecretPiece::Secret(address) => address,
        };
        if !read.contains_key(address) {
            let one = match config
                .materialize(workspace, std::slice::from_ref(piece))
                .await
            {
                Ok(one) => Some(one),
                // No value yet: nothing to hide.
                Err(OneError::NotFound(_)) => None,
                Err(e) if transient(&e) => return Err(e),
                // Refused for good: left out, the others still hidden.
                Err(e) => {
                    tracing::warn!(variable = %name, error = %e, "flows: a resource secret does not read; left out of a log filter");
                    None
                }
            };
            read.insert(address.clone(), one);
        }
        let Some(Some(one)) = read.get(address) else {
            return Ok(None);
        };
        value.push_str(one.expose());
    }
    Ok(Some(SecretValue::new(value)))
}

/// The lines an attempt keeps, given `used` bytes already kept: each filtered, and cut where it
/// asked by position in the line as logged (a secret value
/// across the cut is kept as its marker, whole, and a value hidden ahead of the cut pulls in
/// nothing past it), until the cap, then one [`TRUNCATED`] line (only once: `used` past the cap
/// means it was written). A withheld filter keeps one marker line in place of them
/// ([`LogFilter::lines_marker`]: [`WITHHELD`], or why the values were not built into a filter),
/// as it is: a redactor that was not built would withhold the marker too. The write's lines
/// share one count of matches ([`MATCHES`]): the line that runs it out
/// and the rest of the write are one marker ([`past_matches`]), so a write of lines each just
/// under the count costs no more than one line at it. [`write_logs`] runs it off the runtime's
/// threads, its transaction waiting for it.
pub(crate) fn capped(used: usize, lines: &[LogLine], filter: &LogFilter) -> (Vec<String>, usize) {
    let mut out = Vec::new();
    let mut used = used;
    if used > LOG_CAP {
        return (out, used);
    }
    let withheld;
    let lines = if filter.withheld && !lines.is_empty() {
        withheld = [LogLine::from(filter.lines_marker().as_str())];
        &withheld[..]
    } else {
        lines
    };
    let mut left = MATCHES;
    for line in lines {
        let line = match line.cut {
            _ if filter.withheld => Some(line.text.clone()),
            max => filter.apply_cut_within(&line.text, max.unwrap_or(usize::MAX), &mut left),
        };
        let (line, past) = line.map_or_else(|| (past_matches(), true), |line| (line, false));
        if used + line.len() > LOG_CAP {
            out.push(TRUNCATED.to_owned());
            return (out, LOG_CAP + 1);
        }
        used += line.len();
        out.push(line);
        if past {
            break;
        }
    }
    (out, used)
}

/// The lines of one write of an attempt that may be kept, given whether a private key block was
/// open before them, and whether one is after them (a block printed line by line across
/// writes, its body lines with no shape of their own). Every line inside a block goes; the line
/// that begins it keeps what the shape scrubber keeps of it (its marker), and the text after its
/// END line is kept, as far as the line's cut, which counts from the start of the line as logged.
/// One line in place of the first that went notes how many went in this write ([`dropped`]), so a
/// reader sees the log is not whole.
pub(crate) fn key_blocks(open: bool, lines: &[LogLine]) -> (Vec<LogLine>, bool) {
    let mut open = open;
    let mut kept = Vec::new();
    let mut gone = 0_usize;
    let mut note_at = None;
    for line in lines {
        let (part, now) = key_block_line(&line.text, open);
        open = now;
        let Some(part) = part else {
            gone += 1;
            note_at.get_or_insert(kept.len());
            continue;
        };
        // The part kept ends the line: what of it lies before the line's cut.
        let from = line.text.len() - part.len();
        let cut = match line.cut {
            Some(max) if max <= from => continue,
            Some(max) => Some(max - from),
            None => None,
        };
        kept.push(LogLine {
            text: part.to_owned(),
            cut,
        });
    }
    if let Some(at) = note_at {
        kept.insert(at, LogLine::from(dropped(gone).as_str()));
    }
    (kept, open)
}

/// The note of how many lines of a private key block one write dropped ([`key_blocks`]).
fn dropped(lines: usize) -> String {
    let s = if lines == 1 { "" } else { "s" };
    format!("[{lines} line{s} of a private key block dropped]")
}

/// What a write of `count` lines keeps once the task that filtered it ([`capped`], from `used`
/// bytes) ended: what it kept, or, when it stopped before it was done (a panic, or the runtime
/// shutting down), one marker that says so, counted as any line, and a warning in the server's
/// log, which holds none of the lines. A marker that does not fit
/// under [`LOG_CAP`] is the cap's line, as any line is in [`capped`] (it went past the cap
/// with no such line, and later writes, which read a log past the cap as one that says so, kept
/// nothing without a word).
fn write_kept(
    filtered: Result<(Vec<String>, usize), tokio::task::JoinError>,
    used: usize,
    count: usize,
) -> (Vec<String>, usize) {
    filtered.unwrap_or_else(|stopped| {
        tracing::warn!(
            panicked = stopped.is_panic(),
            "flows: the task that filtered a step's log lines stopped; these log lines are withheld"
        );
        if used > LOG_CAP {
            return (Vec::new(), used);
        }
        let marker = unfiltered(count);
        let used = used.saturating_add(marker.len());
        if used > LOG_CAP {
            return (vec![TRUNCATED.to_owned()], LOG_CAP + 1);
        }
        (vec![marker], used)
    })
}

/// Stores a step attempt's new log lines (redacted and capped) in the caller's transaction.
///
/// # Errors
/// Storage failures.
pub(crate) async fn write_logs(
    conn: &mut sqlx::PgConnection,
    run: &str,
    step: &str,
    attempt: u32,
    lines: &[LogLine],
    filter: &Arc<LogFilter>,
) -> Result<(), OneError> {
    if lines.is_empty() {
        return Ok(());
    }
    let attempt = i32::try_from(attempt).unwrap_or(i32::MAX);
    let (used, open, seq): (i32, bool, i64) = sqlx::query_as(
        "SELECT COALESCE((SELECT log_bytes FROM p_flows.run_steps
                           WHERE run_id = $1 AND step = $2 AND attempt = $3), 0),
                COALESCE((SELECT key_open FROM p_flows.run_steps
                           WHERE run_id = $1 AND step = $2 AND attempt = $3), false),
                COALESCE((SELECT max(seq) FROM p_flows.run_logs
                           WHERE run_id = $1 AND step = $2 AND attempt = $3), 0)",
    )
    .bind(run)
    .bind(step)
    .bind(attempt)
    .fetch_one(&mut *conn)
    .await
    .map_err(pg)?;
    // A private key block printed across this attempt's writes, in any process.
    let (lines, open) = key_blocks(open, lines);
    // Matching a write takes up to a count of matches: off the
    // runtime's threads, the transaction waiting for it.
    let (used, count, filter) = (
        usize::try_from(used).unwrap_or(0),
        lines.len(),
        Arc::clone(filter),
    );
    let (kept, total) = write_kept(
        tokio::task::spawn_blocking(move || capped(used, &lines, &filter)).await,
        used,
        count,
    );
    for (i, line) in kept.iter().enumerate() {
        sqlx::query(
            "INSERT INTO p_flows.run_logs (run_id, step, attempt, seq, line) VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(run)
        .bind(step)
        .bind(attempt)
        .bind(seq + i64::try_from(i).unwrap_or(0) + 1)
        .bind(line)
        .execute(&mut *conn)
        .await
        .map_err(pg)?;
    }
    sqlx::query(
        "UPDATE p_flows.run_steps SET log_bytes = $4, key_open = $5
          WHERE run_id = $1 AND step = $2 AND attempt = $3",
    )
    .bind(run)
    .bind(step)
    .bind(attempt)
    .bind(i32::try_from(total).unwrap_or(i32::MAX))
    .bind(open)
    .execute(&mut *conn)
    .await
    .map_err(pg)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        FilterCache, LOG_CAP, LogFilter, LogLine, REASON_WITHHELD, TRUNCATED, WITHHELD, capped,
        key_blocks, none, part_stopped, write_kept,
    };
    use ever_one_core::{OneError, WorkspaceId};
    use ever_one_crypto::webauthn::b64url;
    use ever_one_deploy_api::workload::{SecretAddress, SecretPiece};
    use ever_one_flow_api::Target;
    use ever_one_flow_api::step::CUT_MARGIN;
    use ever_one_secrets_api::config::{
        ConfigResolver, MAX_RESOLVED_BYTES, ResolveConfig, ResolveRequest, ResolvedConfig,
        ResolvedFile, ResolvedVar, Source,
    };
    use ever_one_secrets_api::redact::{Budget, Redactor, Room};
    use ever_one_secrets_api::{MAX_VALUE_BYTES, SecretValue};
    use std::sync::Arc;

    /// A filter whose values were not built into one (past its budget,
    /// its deadline) stays withheld when narrowed to what may hold the values of resources that
    /// are not broken: narrowing lifts only a broken resource's withholding. Control: a filter
    /// withheld only by a broken resource is lifted for what does not relate to it.
    #[test]
    fn narrowing_never_lifts_a_filter_that_was_not_built() {
        let unbuilt = Arc::new(LogFilter {
            broken: vec!["res_broken".into()],
            ..LogFilter::unbuilt(&ever_one_secrets_api::redact::Unbuilt::Deadline(
                std::time::Duration::from_secs(2),
            ))
        });
        let elsewhere = std::collections::BTreeSet::from(["res_other".to_owned()]);
        assert!(unbuilt.narrowed(&elsewhere).is_withheld());
        let broken = Arc::new(LogFilter {
            broken: vec!["res_broken".into()],
            ..LogFilter::withheld()
        });
        assert!(!broken.narrowed(&elsewhere).is_withheld(), "control");
    }

    /// The resources' parts kept are bounded by what they weigh, not
    /// only by their number: past the bytes, the part used longest ago goes until the rest and
    /// the new one fit, and a part heavier than the bound alone is kept. Bounded by their number
    /// alone, 256 parts would be kept whatever they weighed, each up to some 370 MB of matcher.
    /// Control: within the bytes,
    /// every part stays.
    #[test]
    fn the_parts_kept_are_bounded_by_their_memory() {
        let values: Vec<(String, SecretValue)> = (0..50)
            .map(|n| {
                let value = SecretValue::new(format!("resource-secret-{n:04}-0123456789"));
                (format!("V{n}"), value)
            })
            .collect();
        let filter = || Arc::new(LogFilter::redacting(&values));
        let weight = filter().own.memory();
        assert!(weight > 0, "a part weighs its redactor");
        let now = std::time::Instant::now();
        let kept = |bytes: usize, keys: &[&str]| {
            let cache = std::sync::Mutex::new(super::Timed::new());
            for (n, key) in keys.iter().enumerate() {
                let read = now + std::time::Duration::from_millis(u64::try_from(n).unwrap_or(0));
                super::keep_within(&cache, key, filter(), read, bytes);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let cache = cache.lock().unwrap();
            cache.keys().cloned().collect::<Vec<_>>()
        };
        assert_eq!(
            (
                kept(2 * weight, &["a", "b", "c"]),
                kept(weight / 2, &["a", "b"]),
                kept(3 * weight, &["a", "b", "c"]),
            ),
            (
                vec!["b".to_owned(), "c".to_owned()],
                vec!["b".to_owned()],
                vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            ),
            "(two parts' bytes, half a part's, control: three parts')"
        );
    }

    /// Past the bytes, the part used longest ago goes, not the one that
    /// landed first: `a` landed before `b` but was read since, so `b` goes when `c` lands, not `a`,
    /// the part in use. Control: unread, the first to land goes.
    #[test]
    fn the_part_read_since_outlives_one_that_landed_after_it() {
        let values: Vec<(String, SecretValue)> = (0..50)
            .map(|n| {
                let value = SecretValue::new(format!("resource-secret-{n:04}-0123456789"));
                (format!("V{n}"), value)
            })
            .collect();
        let filter = || Arc::new(LogFilter::redacting(&values));
        let weight = filter().own.memory();
        let now = std::time::Instant::now();
        let kept = |read_a: bool| {
            let cache = std::sync::Mutex::new(super::Timed::new());
            let tick = || std::thread::sleep(std::time::Duration::from_millis(2));
            super::keep_within(&cache, "a", filter(), now, 2 * weight);
            tick();
            super::keep_within(&cache, "b", filter(), now, 2 * weight);
            tick();
            if read_a {
                assert!(super::fresh_in(&cache, "a").is_some(), "a is served");
                tick();
            }
            super::keep_within(&cache, "c", filter(), now, 2 * weight);
            let cache = cache.lock().unwrap();
            cache.keys().cloned().collect::<Vec<_>>()
        };
        assert_eq!(
            (kept(true), kept(false)),
            (
                vec!["a".to_owned(), "c".to_owned()],
                vec!["b".to_owned(), "c".to_owned()],
            ),
            "(a read since, control: unread)"
        );
    }

    /// A write whose filtering task stopped (here, a panic) is
    /// withheld, saying so, the marker counted as any line. Just under the cap, where the
    /// marker does not fit, the cap's line is written in its place, as for any line; before, the
    /// marker went past the cap with no such line. Control: a write filtered is kept as filtered.
    #[tokio::test]
    async fn a_write_whose_filter_stopped_is_withheld_saying_so() {
        let stop = || {
            tokio::task::spawn_blocking(|| -> (Vec<String>, usize) { panic!("the filter stopped") })
        };
        let marker = ever_one_secrets_api::redact::unfiltered(2);
        let used = 10 + marker.len();
        assert_eq!(write_kept(stop().await, 10, 2), (vec![marker], used));
        assert_eq!(
            write_kept(stop().await, LOG_CAP - 20, 2),
            (vec![TRUNCATED.to_owned()], LOG_CAP + 1),
            "just under the cap"
        );
        assert_eq!(
            write_kept(Ok((vec!["a".to_owned()], 11)), 10, 1),
            (vec!["a".to_owned()], 11),
            "control"
        );
    }

    /// What `f` logs on this thread, each event's fields written out, a line each.
    fn logged(f: impl FnOnce()) -> String {
        use std::fmt::Write as _;
        use std::sync::{Arc, Mutex, PoisonError};
        struct Fields<'a>(&'a mut String);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, " {}={value:?}", field.name());
            }
        }
        struct Capture(Arc<Mutex<String>>);
        impl tracing::Subscriber for Capture {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                let mut text = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                event.record(&mut Fields(&mut text));
                text.push('\n');
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let text = Arc::new(Mutex::new(String::new()));
        tracing::subscriber::with_default(Capture(Arc::clone(&text)), f);
        text.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// A use whose part's build stopped (here, a panic that quotes
    /// the value it was handling) is withheld, and the server's log says the build panicked, not
    /// the panic's message, never the task's error whole. Control: the same log line
    /// with the task's error written out holds the value, so the capture sees what is logged.
    #[tokio::test]
    async fn a_part_whose_build_stopped_is_logged_without_its_panic() {
        const VALUE: &str = "a-secret-value-0123456789";
        let stopped =
            tokio::task::spawn_blocking(|| -> u8 { panic!("byte index 3 is out of `{VALUE}`") })
                .await;
        let Err(stopped) = stopped else {
            panic!("the task ended")
        };
        let mut withheld = false;
        let log = logged(|| withheld = part_stopped(&stopped).withheld);
        let control = logged(|| tracing::warn!(error = %stopped, "control"));
        assert_eq!(
            (
                withheld,
                log.contains(VALUE),
                log.contains("panicked=true"),
                control.contains(VALUE)
            ),
            (true, false, true, true),
            "(withheld, the log: the value, that it panicked; control: the task's error logged)"
        );
    }

    /// The lines of one write share one count of matches. Three lines
    /// of 5,000 `a` against nested values (`a`×8 … `a`×200) meet some 945,000 each, under the
    /// count alone: the first is hidden, the second runs the count out, and it and the third are
    /// one marker. With a count per line, the write would be looked through in full, its
    /// transaction open. Control: a write of one such line is hidden.
    #[test]
    fn a_write_of_lines_near_the_count_stops_at_it_and_withholds_the_rest() {
        let nested: Vec<(String, SecretValue)> = (8..=200)
            .map(|n| (format!("A{n}"), SecretValue::new("a".repeat(n))))
            .collect();
        let filter = LogFilter::redacting(&nested);
        let line = "a".repeat(5000);
        let lines = [
            LogLine::from(line.as_str()),
            LogLine::from(line.as_str()),
            LogLine::from(line.as_str()),
        ];
        let (kept, _) = capped(0, &lines, &filter);
        assert_eq!(
            kept,
            vec![
                "[redacted:A200]".to_owned(),
                ever_one_secrets_api::redact::past_matches(),
            ]
        );
        let (one, _) = capped(0, &lines[..1], &filter);
        assert_eq!(one, vec!["[redacted:A200]".to_owned()], "control");
    }

    /// A resources' part whose build began before the one kept under
    /// its key never replaces it, however late it lands (it may miss a value set between the two
    /// reads). Control: one that began after it does.
    #[test]
    fn a_build_that_began_before_the_one_kept_never_replaces_it() {
        let cache = FilterCache::default();
        let early = std::time::Instant::now();
        let late = early + std::time::Duration::from_millis(5);
        cache.put_built("key", Arc::new(LogFilter::withheld()), late);
        cache.put_built("key", Arc::new(LogFilter::plain()), early);
        assert!(
            cache.get("key").is_some_and(|f| f.is_withheld()),
            "the build kept is the one that began later"
        );
        let later = late + std::time::Duration::from_millis(5);
        cache.put_built("key", Arc::new(LogFilter::plain()), later);
        assert!(
            cache.get("key").is_some_and(|f| !f.is_withheld()),
            "control: one that began later replaces it"
        );
    }

    /// A resources' part whose read and build took longer than
    /// [`super::FILTER_TTL`] (waiting for room in the process's matcher builds) is served once it
    /// lands: its age counts from then. Counted from the read, it would land expired and the next
    /// use would build it again; under load every build would be thrown away. Controls: a fresh use
    /// asked after its read is still not served it, and one asked before is.
    #[test]
    fn a_build_that_waited_past_the_filters_life_is_served_once_it_lands() {
        let cache = FilterCache::default();
        let second = std::time::Duration::from_secs(1);
        let Some(asked_before) =
            std::time::Instant::now().checked_sub(super::FILTER_TTL + second * 10)
        else {
            panic!("the monotonic clock began less than 70 s ago: no instant that long ago");
        };
        let (read, asked_after) = (asked_before + second, asked_before + second * 2);
        cache.put_built("key", Arc::new(LogFilter::plain()), read);
        assert_eq!(
            (
                cache.get("key").is_some(),
                cache.since("key", Some(asked_after)).is_some(),
                cache.since("key", Some(asked_before)).is_some(),
            ),
            (true, false, true),
            "(served, to a fresh use asked after its read, to one asked before)"
        );
    }

    /// A build that lands now, whose read began longer than [`super::READ_AGE`] ago, is not served,
    /// though it landed less than [`super::FILTER_TTL`] ago: aged from its landing alone, it would
    /// be served for a whole [`super::FILTER_TTL`] after it landed, however long its read took.
    /// Control: one read less than [`super::READ_AGE`] ago is.
    #[test]
    fn a_read_older_than_its_bound_is_not_served_however_late_it_landed() {
        let cache = FilterCache::default();
        let second = std::time::Duration::from_secs(1);
        let now = std::time::Instant::now();
        let (Some(old), Some(young)) = (
            now.checked_sub(super::READ_AGE + second),
            now.checked_sub(super::READ_AGE.saturating_sub(second)),
        ) else {
            panic!("the monotonic clock began less than 111 s ago: no instant that long ago");
        };
        cache.put_built("old", Arc::new(LogFilter::plain()), old);
        cache.put_built("young", Arc::new(LogFilter::plain()), young);
        assert_eq!(
            (
                cache.get("old").is_some(),
                cache.since("old", None).is_some(),
                cache.get("young").is_some(),
            ),
            (false, false, true),
            "(read too long ago: served, served to a use asked before; control: read in time)"
        );
    }

    #[test]
    fn a_logged_secret_value_is_redacted_and_a_plain_value_is_kept() {
        let filter =
            LogFilter::redacting(&[("DB_PASSWORD".into(), SecretValue::new("hunter2hunter2"))]);
        let (kept, _) = capped(
            0,
            &["login with hunter2hunter2".into(), "plain value 42".into()],
            &filter,
        );
        assert_eq!(kept[0], "login with [redacted:DB_PASSWORD]");
        assert_eq!(
            kept[1], "plain value 42",
            "control: a plain value is kept as is"
        );
    }

    #[test]
    fn the_cap_writes_one_truncated_line_and_then_nothing() {
        let redactor = LogFilter::plain();
        let line = "x".repeat(1024);
        let lines: Vec<LogLine> = (0..300).map(|_| LogLine::from(line.as_str())).collect();
        let (kept, used) = capped(0, &lines, &redactor);
        assert_eq!(kept.len(), 257, "256 KiB of lines, then the marker");
        assert_eq!(kept.last().map(String::as_str), Some(TRUNCATED));
        assert!(used > LOG_CAP);
        let (more, _) = capped(used, &lines, &redactor);
        assert!(more.is_empty(), "nothing after the marker");
        // Control: under the cap nothing is cut.
        let (few, _) = capped(0, &lines[..10], &redactor);
        assert_eq!(few.len(), 10);
    }

    #[test]
    fn lines_whose_secrets_do_not_read_are_withheld() {
        let (kept, _) = capped(
            0,
            &["token abc".into(), "more".into()],
            &LogFilter::withheld(),
        );
        assert_eq!(kept, [WITHHELD]);
        // Control: nothing logged, nothing written.
        let (none, _) = capped(0, &[], &LogFilter::withheld());
        assert_eq!(none, Vec::<String>::new());
    }

    /// A step's filter hides the workspace's values, kept apart and shared, and its
    /// resources' values, both in one line (control: a plain word is kept; without the
    /// workspace's redactor its value is not known; withheld text names no value).
    #[test]
    fn the_workspace_values_and_the_resources_are_hidden_together() {
        let workspace = Arc::new(Redactor::new([(
            "WS_TOKEN",
            &SecretValue::new("ws-secret-0123456789"),
        )]));
        let filter =
            LogFilter::redacting(&[("DB_PASSWORD".into(), SecretValue::new("hunter2hunter2"))])
                .with_workspace(workspace);
        let (kept, _) = capped(
            0,
            &["plain-word ws-secret-0123456789 hunter2hunter2".into()],
            &filter,
        );
        assert_eq!(
            kept,
            ["plain-word [redacted:WS_TOKEN] [redacted:DB_PASSWORD]"]
        );
        let own_only = filter.with_workspace(none());
        assert_eq!(
            own_only.reason("plain-word ws-secret-0123456789"),
            "plain-word ws-secret-0123456789",
            "control: without the workspace's redactor its value is not known"
        );
        assert_eq!(LogFilter::withheld().reason("token abc"), REASON_WITHHELD);
    }

    /// A line cut where it asked is cut once filtered, so a value across the cut leaves no
    /// part of itself, only a part of its marker; the cut lands on a character boundary. Control:
    /// a plain line is cut at the length asked, and a line that asked for no cut is kept whole.
    #[test]
    fn a_line_is_cut_once_it_is_filtered() {
        let value = "hunter2hunter2hunter2";
        let filter = LogFilter::redacting(&[("DB_PASSWORD".into(), SecretValue::new(value))]);
        let across = LogLine {
            text: format!("{}{value} tail", "w".repeat(90)),
            cut: Some(100),
        };
        let plain = LogLine {
            text: "p".repeat(150),
            cut: Some(100),
        };
        let wide = LogLine {
            text: format!("{}é", "w".repeat(99)),
            cut: Some(100),
        };
        let whole = LogLine::from("q".repeat(150).as_str());
        let (kept, _) = capped(0, &[across, plain, wide, whole], &filter);
        assert!(!kept[0].contains("hunter2"), "{}", kept[0]);
        assert_eq!(kept[0], format!("{}[redacted:", "w".repeat(90)));
        assert_eq!(kept[1], "p".repeat(100), "control");
        assert_eq!(kept[2], "w".repeat(99), "a character boundary");
        assert_eq!(kept[3].len(), 150, "control: no cut asked");
    }

    /// A line is cut where its raw text is cut, so a known value
    /// hidden ahead of the cut, shrunk to its marker, does not pull later text in. An answer (a
    /// listing of values) holds [`CUT_MARGIN`] bytes of known values (48 of 4 KiB), a little text,
    /// then a known value that runs past the window a step reads (`EXCERPT + CUT_MARGIN` bytes of
    /// the answer, as `http_request` reads it), so the line holds only that value's head, which
    /// matches no pattern. Cut once the values became their markers, at 4,104 bytes of the filtered
    /// line, the cut would fall past the text between and keep the head. Control: the line keeps
    /// its label, the text before the first value and that value's marker, whole: the value starts
    /// before the cut and ends past it.
    #[test]
    fn a_line_is_cut_where_its_raw_text_is_cut() {
        // `http_request`'s excerpt (flow-steps-core's `net::EXCERPT`; plugins never depend on
        // each other), and the window it reads.
        const EXCERPT: usize = 4 * 1024;
        const LABEL: &str = "answer: ";
        const VALUE: usize = 4 * 1024;
        let count = CUT_MARGIN / VALUE;
        assert_eq!(count * VALUE, CUT_MARGIN);
        const { assert!(VALUE <= MAX_VALUE_BYTES) };
        let mut values: Vec<(String, SecretValue)> = (0..count)
            .map(|n| {
                let value = format!("k{n:02}-").repeat(VALUE / 4);
                (format!("KNOWN_{n:02}"), SecretValue::new(value))
            })
            .collect();
        let straddling = "s3cr3t-tail-".repeat(300);
        values.push(("STRADDLING".into(), SecretValue::new(&straddling)));
        let filter = LogFilter::redacting(&values);
        let mut answer = String::from("dump: ");
        answer.extend(values[..count].iter().map(|(_, v)| v.expose()));
        answer.push_str(&"between ".repeat(125));
        let from = answer.len();
        answer.push_str(&straddling);
        answer.truncate(EXCERPT + CUT_MARGIN);
        assert!(from < answer.len() && answer.len() - from < straddling.len());
        let line = LogLine {
            text: format!("{LABEL}{answer}"),
            cut: Some(LABEL.len() + EXCERPT),
        };
        let (kept, _) = capped(0, &[line], &filter);
        assert!(!kept[0].contains("s3cr3t"), "{}", kept[0]);
        assert_eq!(kept[0], "answer: dump: [redacted:KNOWN_00]");
    }

    /// A short answer cut past its end keeps its
    /// tail when a marker is longer than the value it hides: it is cut to the length asked,
    /// never to the line's (cut to the line's, it would read
    /// `answer: {"user":"app","password":"[redacted:DB_PASSWOR`).
    #[test]
    fn a_short_line_cut_past_its_end_keeps_its_tail() {
        let filter = LogFilter::redacting(&[("DB_PASSWORD".into(), SecretValue::new("hunter2!"))]);
        let line = LogLine {
            text: r#"answer: {"user":"app","password":"hunter2!","ok":true}"#.into(),
            cut: Some(4_104),
        };
        let (kept, _) = capped(0, &[line], &filter);
        assert_eq!(
            kept,
            [r#"answer: {"user":"app","password":"[redacted:DB_PASSWORD]","ok":true}"#]
        );
    }

    /// A fake configuration: one resource whose plain file with `render: true` holds a secret
    /// between two texts, the second [`filler`].
    struct Rendered;

    /// The secret the rendered file holds.
    const HELD: &str = "rendered-secret-4k9w2q";

    /// The rendered file's text after its secret: 2 KiB, no part of it repeated.
    fn filler() -> String {
        (0..300)
            .map(|n| format!("{n:06}-"))
            .collect::<Vec<_>>()
            .concat()
    }

    #[async_trait::async_trait]
    impl ResolveConfig for Rendered {
        async fn resolve(&self, _: &ResolveRequest) -> Result<ResolvedConfig, OneError> {
            let address = SecretAddress {
                backend: "ever".into(),
                address: "slot/DB_PASSWORD".into(),
                version: None,
            };
            Ok(ResolvedConfig {
                env: Vec::new(),
                files: vec![ResolvedFile {
                    name: "APP_CONF".into(),
                    mount_path: "/etc/app.conf".into(),
                    mode: 0o444,
                    uid: None,
                    gid: None,
                    content: None,
                    secret: vec![
                        SecretPiece::Text("user app uses ".into()),
                        SecretPiece::Secret(address),
                        SecretPiece::Text(format!(" then {}", filler())),
                    ],
                    source: Source {
                        scope: "resource".into(),
                        environment_name: None,
                        variable_id: None,
                        kind: None,
                        via: Vec::new(),
                    },
                }],
                config_hash: String::new(),
            })
        }

        async fn materialize(
            &self,
            _: WorkspaceId,
            pieces: &[SecretPiece],
        ) -> Result<SecretValue, OneError> {
            let value: String = pieces
                .iter()
                .map(|piece| match piece {
                    SecretPiece::Text(text) => text.as_str(),
                    SecretPiece::Secret(_) => HELD,
                })
                .collect();
            Ok(SecretValue::new(value))
        }
    }

    /// A value made of text and
    /// secrets (a variable that references one, here a plain file with `render: true`) may hold
    /// up to 1 MiB, past the window a step reads beyond a cut ([`CUT_MARGIN`]), so the answer
    /// holds only its head, which matches no pattern (built directly here, from a shorter file,
    /// so the redactor stays small). Each secret such a value holds is hidden on its own too,
    /// within its backend's limit. Otherwise the answer would read `answer: user app uses
    /// rendered-secret-4k9w2q then 000000-…`. Control: the file's text is kept.
    #[tokio::test]
    async fn a_secret_held_in_a_long_rendered_file_is_hidden_on_its_own() {
        const { assert!(MAX_RESOLVED_BYTES > CUT_MARGIN) };
        let config = ConfigResolver::new();
        config.install(Arc::new(Rendered)).unwrap();
        let filter = super::resources_filter(
            &config,
            WorkspaceId::new(),
            &[Target::Resource("res_app".into())],
            Budget::DEFAULT,
            Room::of("test"),
        )
        .await
        .unwrap();
        let file = format!("user app uses {HELD} then {}", filler());
        let line = LogLine {
            text: format!("answer: {}", &file[..1_024]),
            cut: Some(512),
        };
        let (kept, _) = capped(0, &[line], &filter);
        assert!(!kept[0].contains(HELD), "{}", kept[0]);
        assert!(
            kept[0].starts_with("answer: user app uses [redacted:APP_CONF] then 000000-"),
            "control: {}",
            kept[0]
        );
        assert!(kept[0].len() <= 512, "{}", kept[0]);
    }

    /// A fake configuration: one resource whose variables hold [`TOKEN`] among texts of `?~>`
    /// ([`around`]); one is the secret alone, two hold [`OTHER`] too. It counts each secret's
    /// reads.
    #[derive(Default)]
    struct Holding(std::sync::Mutex<std::collections::BTreeMap<String, usize>>);

    /// A secret [`Holding`]'s variables hold.
    const TOKEN: &str = "held-t0ken-Zq9";

    /// The other secret [`Holding`]'s variables hold.
    const OTHER: &str = "other-s3cret-7Kp";

    /// `groups` times `?~>`: its URL-safe base64 holds `_` or `-` in every group of three bytes,
    /// so a value's standard chunks match none of a value made of it.
    fn around(groups: usize) -> String {
        "?~>".repeat(groups)
    }

    /// A secret piece at `slot/<name>`.
    fn slot(name: &str) -> SecretPiece {
        SecretPiece::Secret(SecretAddress {
            backend: "ever".into(),
            address: format!("slot/{name}"),
            version: None,
        })
    }

    impl Holding {
        /// How many times each secret was read, by address.
        fn reads(&self) -> std::collections::BTreeMap<String, usize> {
            self.0.lock().map_or_default(|reads| reads.clone())
        }
    }

    #[async_trait::async_trait]
    impl ResolveConfig for Holding {
        async fn resolve(&self, _: &ResolveRequest) -> Result<ResolvedConfig, OneError> {
            let text = |text: &str| SecretPiece::Text(text.into());
            let variable = |name: &str, secret: Vec<SecretPiece>| ResolvedVar {
                name: name.into(),
                value: None,
                secret,
                source: Source {
                    scope: "resource".into(),
                    environment_name: None,
                    variable_id: None,
                    kind: None,
                    via: Vec::new(),
                },
            };
            Ok(ResolvedConfig {
                env: vec![
                    variable(
                        "LINK_A",
                        vec![
                            text(&format!("a={}", around(10))),
                            slot("TOKEN"),
                            text(&around(20)),
                        ],
                    ),
                    variable(
                        "LINK_B",
                        vec![
                            text("bb="),
                            slot("TOKEN"),
                            text(";"),
                            slot("OTHER"),
                            text(&around(5)),
                        ],
                    ),
                    variable(
                        "LINK_C",
                        vec![
                            text(&format!("c={}", around(1))),
                            slot("OTHER"),
                            slot("TOKEN"),
                        ],
                    ),
                    variable("TOKEN", vec![slot("TOKEN")]),
                ],
                files: Vec::new(),
                config_hash: String::new(),
            })
        }

        async fn materialize(
            &self,
            _: WorkspaceId,
            pieces: &[SecretPiece],
        ) -> Result<SecretValue, OneError> {
            let mut value = String::new();
            for piece in pieces {
                match piece {
                    SecretPiece::Text(text) => value.push_str(text),
                    SecretPiece::Secret(address) => {
                        if let Ok(mut reads) = self.0.lock() {
                            *reads.entry(address.address.clone()).or_default() += 1;
                        }
                        value.push_str(if address.address == "slot/TOKEN" {
                            TOKEN
                        } else {
                            OTHER
                        });
                    }
                }
            }
            Ok(SecretValue::new(value))
        }
    }

    /// The filter of [`Holding`]'s resource.
    async fn holding_filter(holding: Arc<Holding>) -> LogFilter {
        let config = ConfigResolver::new();
        config.install(holding).unwrap();
        super::resources_filter(
            &config,
            WorkspaceId::new(),
            &[Target::Resource("res_app".into())],
            Budget::DEFAULT,
            Room::of("test"),
        )
        .await
        .unwrap()
    }

    /// A secret held inside a longer value is hidden in
    /// that value's URL-safe base64 wherever it sits, here two bytes past the start of a group of
    /// three, in a line that ends past the secret but before the value's end (as in a line past
    /// the window a step reads beyond a cut, the value too long to fit in it). The secret's own
    /// URL-safe base64 is in the value's only where it starts a group, and the value's standard
    /// chunks match none of a stream that holds `-` or `_`. Otherwise the secret's groups would be
    /// kept. Control: the stream printed whole is hidden as the value.
    #[tokio::test]
    async fn a_held_secret_is_hidden_in_the_url_safe_base64_of_its_value() {
        let filter = holding_filter(Arc::default()).await;
        let value = format!("a={}{TOKEN}{}", around(10), around(20));
        let at = 2 + 30;
        assert_eq!(value.find(TOKEN), Some(at));
        let end = at + TOKEN.len();
        let stream = b64url(value.as_bytes());
        let inside = &stream[at.div_ceil(3) * 4..end / 3 * 4];
        let lines = [
            format!("answer: {}", &stream[..end.div_ceil(3) * 4 + 8]),
            format!("answer: {stream}"),
        ]
        .map(|text| LogLine { text, cut: None });
        let (kept, _) = capped(0, &lines, &filter);
        assert!(!kept[0].contains(inside), "{}", kept[0]);
        assert!(kept[0].contains("[redacted:"), "{}", kept[0]);
        assert_eq!(kept[1], "answer: [redacted:LINK_A]", "control");
    }

    /// A secret that several values hold is read once for
    /// a filter, not once inside each value and again on its own for each; the values are put
    /// together from what was read, a value being its pieces in order. Read inside each value,
    /// TOKEN would be read 7 times and OTHER 4. Control: each value, and each secret on its own, is
    /// still hidden.
    #[tokio::test]
    async fn a_secret_several_values_hold_is_read_once() {
        let holding = Arc::new(Holding::default());
        let filter = holding_filter(holding.clone()).await;
        assert_eq!(
            holding.reads(),
            std::collections::BTreeMap::from([
                ("slot/OTHER".to_owned(), 1),
                ("slot/TOKEN".to_owned(), 1)
            ])
        );
        let lines = [
            format!("a={}{TOKEN}{}", around(10), around(20)),
            format!("bb={TOKEN};{OTHER}{}", around(5)),
            format!("c={}{OTHER}{TOKEN}", around(1)),
            format!("token {TOKEN} other {OTHER}"),
        ]
        .map(|text| LogLine { text, cut: None });
        let (kept, _) = capped(0, &lines, &filter);
        assert_eq!(
            kept,
            [
                "[redacted:LINK_A]",
                "[redacted:LINK_B]",
                "[redacted:LINK_C]",
                "token [redacted:TOKEN] other [redacted:LINK_B]"
            ],
            "control"
        );
    }

    /// A line that ends a private key block opened before it
    /// keeps the text after the block's END line, cut where the line as logged is cut: a cut
    /// counts from the start of the line, not of the text kept. Cut to the line's length, the kept
    /// text would reach past the line's cut (`after-` and all forty `x`), and a line whose cut lies
    /// inside the block would keep its text after the END line. Control: a line
    /// with no cut keeps all of that text.
    #[test]
    fn a_kept_tail_is_cut_where_its_line_is_cut() {
        let end = "-----END PRIVATE KEY-----";
        let lines = [
            LogLine {
                text: format!("{}{end} after-{}", "k".repeat(20), "x".repeat(40)),
                cut: Some(60),
            },
            LogLine {
                text: format!("{}{end} beyond", "k".repeat(20)),
                cut: Some(30),
            },
        ];
        for line in lines {
            let (kept, open) = key_blocks(true, std::slice::from_ref(&line));
            assert!(!open);
            let (shown, _) = capped(0, &kept, &LogFilter::plain());
            let whole = LogLine {
                cut: None,
                ..line.clone()
            };
            let (all, _) = key_blocks(true, &[whole]);
            let (all, _) = capped(0, &all, &LogFilter::plain());
            if line.cut == Some(60) {
                assert_eq!(shown, [format!(" after-{}", "x".repeat(8))]);
                assert_eq!(all, [format!(" after-{}", "x".repeat(40))], "control");
            } else {
                assert!(shown.is_empty(), "{shown:?}");
                assert_eq!(all, [" beyond"], "control");
            }
        }
    }

    /// A private key block's lines go across writes, the state carried from one write to
    /// the next; the line that begins it keeps its marker once filtered, the text after its END
    /// line is kept, and a cut asked for stays with its line. Each write notes how many of its
    /// lines went, where the first went (before: nothing said so). Control: a
    /// certificate is kept.
    #[test]
    fn a_private_key_block_goes_across_writes() {
        let first = [
            LogLine::from("before"),
            LogLine::from("-----BEGIN PRIVATE KEY-----"),
            LogLine::from("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"),
        ];
        let (kept, open) = key_blocks(false, &first);
        assert!(open);
        let (shown, _) = capped(0, &kept, &LogFilter::plain());
        assert_eq!(
            shown,
            [
                "before",
                "[redacted:private-key]",
                "[1 line of a private key block dropped]"
            ]
        );
        let second = [
            LogLine::from("Zm9vYmFyYmF6cXV4"),
            LogLine::from("-----END PRIVATE KEY-----"),
            LogLine {
                text: "after".repeat(4),
                cut: Some(5),
            },
        ];
        let (kept, open) = key_blocks(open, &second);
        assert!(!open);
        let (shown, _) = capped(0, &kept, &LogFilter::plain());
        assert_eq!(shown, ["[2 lines of a private key block dropped]", "after"]);
        let cert = [
            LogLine::from("-----BEGIN CERTIFICATE-----"),
            LogLine::from("MIIDdzCCAl"),
            LogLine::from("-----END CERTIFICATE-----"),
        ];
        let (kept, open) = key_blocks(false, &cert);
        assert!(!open);
        assert_eq!(kept, cert, "control: a certificate is kept");
    }

    #[test]
    fn a_credential_shape_is_scrubbed_even_when_its_value_is_unknown() {
        let (kept, _) = capped(
            0,
            &["fetch https://ops:pa55word-xyz@example.org/x".into()],
            &LogFilter::plain(),
        );
        assert!(!kept[0].contains("pa55word-xyz"), "{kept:?}");
    }
}
