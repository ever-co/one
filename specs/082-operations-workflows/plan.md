# Plan H61: operations workflows

Spec: [spec.md](spec.md).

**Names.** Step and trigger kind ids are snake_case words (D2): `run_command`, `http_request`, `ask_operator`,
`run_workflow`, `copy_data`; trigger ids keep their dots (`discovery.item.found`). Actions and permissions follow spec
decision 12 plus the additive set of D1 (`flows.delete`, `flows.versions.*`, `flows.templates.list`,
`flows.runs.approve`, `flows.hooks.rotate`, `flows:approve`).

## 1. Shape

```text
 list editor ─┐                        crates/contracts/flow (T1): Document ever-flow/v1, canonical form, validator,
 canvas ──────┼─▶ flows.save ─▶ validate(doc, Kinds view, Authorizer) ─▶ p_flows.workflows + versions + triggers
 CLI/MCP/file ┘                       ▲ FlowSteps slot ◀── flows (if, run_workflow, approve) │ flow-steps-core (check,
                                      │                    wait, notify, http_request) │ deployments │ backups │
                                      │                    discovery (adopted verbs) │ flow-steps-fake │ …
                                      │ FlowTriggers ◀──── flows (manual, schedule, webhook) │ sources (push) │
                                      │                    discovery (item found/gone, certificate) │ …
 outbox ─▶ durable consumer flows.triggers ─▶ match ─▶ Holds slot ─▶ debounce bucket ─▶ program flows.fire
 job flows.schedule_due (each minute, crates/contracts/schedule) ─┐                     │
 POST /v1/hooks/flows/{wfh} (signed) │ flows.run (manual) ────────┴─▶ start_run (concurrency rule, limits)
                                                                     ─▶ program flows.run (H02): one label per step
                                                                        phase; actions through invoke as
                                                                        Principal::Workflow (the saver's rights)
```

`flows` knows no step or trigger kind by name except the four it owns (`if`, `run_workflow`, `approve`, and the
`manual`, `schedule`, `webhook` triggers). Every other kind is a registration by the plugin that owns the capability.

## 2. What the plan builds on

- H02's programs: `Program`, `contribute`, `Starter::{start, signal, get}`, exclusivity groups with `Queue`,
  `Supersede`, `Refuse`, `Flow::{next, sleep, until, call}`, `start_child`, `on_cancel`, `ProgramHarness` with crash
  points, and the `programs.*` actions (`programs.signal wake`).
- The action layer (`ActionRegistry`, `invoke`) authorises a `Principal` per call. `Principal` is `#[non_exhaustive]`;
  this plan adds `Principal::Workflow` (D4), shaped like `Assistant { on_behalf_of }`.
- Durable consumers: `EventConsumer { name, wants(type), handle(&Event) }`; an `Event` has no workspace field, the topic
  carries it (`discovery:<workspace>`). `source.changed` carries `resource_id`, `ref`, `commit`, `matched_paths`,
  `delivery` and `changed_paths`; `discovery.item.*` carries `first_scan`.
- `Schedule { kind, every, payload }` is interval-only; calendar schedules come from `crates/contracts/schedule` (H19
  decision 5).
- Notifications: any plugin can append `notify.requested { account_ids, title, body?, href? }`; `teams.members` lists
  members. H09's `Redactor` and `crates/outbound::public` exist.
- The other step kinds (deploy, rollback, backup, restore, monitors, approvals with role rules, operator proposals) are
  registered by the plugins of H10, H15, H16, H17, H23, H49 and H52 as each is built; `discovery.act` (H59) runs the
  verbs on adopted items.

## 3. The document `ever-flow/v1`

```json
{ "schema": "ever-flow/v1", "name": "Deploy main safely", "description": "…",
  "inputs":   { "app": { "type": "resource", "required": true, "description": "…" } },
  "settings": { "concurrency": "queue", "timeout": "2h", "hosts": ["hooks.example.org"] },
  "triggers": [ { "kind": "push", "filter": { "resource": "{{inputs.app}}", "branch": "main" },
                  "debounce": "30s", "hold": "release" } ],
  "steps": {
    "backup": { "kind": "backup",  "on": { "resource": "{{inputs.app}}" }, "with": { "scope": "databases" } },
    "deploy": { "kind": "deploy",  "on": { "resource": "{{inputs.app}}" }, "with": { "commit": "{{trigger.commit}}" },
                "timeout": "20m", "retry": { "attempts": 2, "backoff": "30s" } },
    "check":  { "kind": "check",   "with": { "http": { "url": "{{steps.deploy.address}}", "expect": "2xx" }, "for": "2m" } },
    "undo":   { "kind": "rollback", "on": { "resource": "{{inputs.app}}" }, "with": { "data": true } },
    "tell":   { "kind": "notify",  "with": { "to": "saver", "title": "Rolled back {{trigger.commit_short}}" },
                "layout": { "x": 480, "y": 360 } } },
  "edges": [ { "from": "backup", "to": "deploy", "when": "success" }, { "from": "deploy", "to": "check", "when": "success" },
             { "from": "check", "to": "undo", "when": "failure" }, { "from": "undo", "to": "tell", "when": "always" } ] }
```

- **Fields.** `inputs` types: `string`, `number`, `boolean`, `enum` (`values`), `resource`, `environment`, `node`,
  `project`; never a secret. `settings.concurrency`: `queue` (default), `one_at_a_time`, `skip_while_running`;
  `settings.timeout` (default `24h`, at most `7d`); `settings.hosts` (the only hosts `http_request` may call). A step:
  `kind`, `name?`, `on?` (one of `resource`, `node`, `environment`, `project`; `group` once H26 is built), `with`,
  `timeout?`, `retry? { attempts ≤ 5, backoff }`, `layout? { x, y }` (canvas position, kept by the list editor). `when`:
  `success`, `failure`, `always`, `true`, `false`. Durations are strings `^\d+(s|m|h|d)$`.
- **Placeholders** `{{ ns.path }}` (spec decision 3): `trigger.<field>` (declared by every trigger kind of the
  document), `inputs.<name>`, `steps.<id>.<output>` (declared outputs of an ancestor step), `workspace.id|name`. No
  operators, no functions. Text `${{ … }}` is H09's grammar and is passed through untouched to the action that
  receives it (variables keep their references).
- **Conditions** of an `if` step are data: `{ "all" | "any": [ … ] }`, `{ "not": … }`, `{ "left": "{{…}}", "op":
  "eq|ne|lt|le|gt|ge|contains|matches|exists", "right": <value> }`; `matches` is a glob.
- **Canonical form:** keys sorted (every object key is printable ASCII ≤ 64 bytes, so byte order equals the editors'
  UTF-16 order), integers only (≤ 2^53), no insignificant whitespace, `edges` sorted by `(from, to, when)`, `triggers`
  in document order, `steps` by id. `hash` = SHA-256 of the canonical bytes. The Rust canonicaliser and the console's
  TypeScript one are checked against one fixture set (`crates/contracts/flow/fixtures/canonical/`).
- **Limits:** 50 steps, 10 triggers, 200 edges, 30 inputs, ids `[a-z][a-z0-9_]{0,39}`, 256 KiB per document.
- **Validation** (`validate(doc, &KindsView, saver) -> Vec<Problem { code, path, step?, message }>`, every code
  tested with a control): `schema` (unknown field, wrong type), `limits.*`, `entry.count` (exactly one step without
  incoming edges), `cycle`, `unreachable`, `edge.unknown_step`, `edge.when` (`true`/`false` only from `if`, and only
  from it), `edge.duplicate`, `kind.unknown` (names the owner when known: "needs plugin backups"), `trigger.unknown`,
  `trigger.filter`, `with.schema` (against the kind's input schema), `on.required`, `on.kind`, `verb.unsupported` (the
  kind's own save-time check, A-H61-9), `placeholder.unresolved`, `secret.value` (a literal that looks like a secret
  value, H09's `looks`: use a reference), `host.undeclared`, `permission.missing` (the saver lacks a step's permission,
  A-H61-6). A stored document whose kind's plugin is later switched off is marked `needs_plugin` on read and cannot run.

## 4. Data model (`p_flows`)

| Table | Columns |
|---|---|
| `workflows` | `id wfl_…`, `workspace_id`, `project_id` (null = workspace scope), `name`, `state` (`active`, `paused`), `paused_reason`, `current_version`, `saved_by`, `saved_at`, `created_by`, `created_at`, `deleted_at` |
| `versions` | `workflow_id`, `version`, `document jsonb` (canonical), `hash`, `kinds text[]`, `permissions text[]`, `saved_by`, `saved_at`; key `(workflow_id, version)` |
| `triggers` | `workflow_id`, `idx`, `kind`, `event_types text[]`, `filter jsonb`, `debounce_ms`, `hold_rule` (`release`, `drop`), `cron`, `timezone`, `next_fire_at`, `hook_id`; rebuilt from the current version on every save and pause |
| `hooks` | `id wfh_…`, `workflow_id`, `trigger_idx`, `secret_sealed` (`Sealer`, AAD `flows:hook:{id}`, a `sealed_columns` entry), `created_at`, `rotated_at` |
| `runs` | `id wfr_…`, `workspace_id`, `workflow_id`, `version`, `trigger jsonb` (`kind`, `idx`, `event`, `occurrence`, `fields`: names and ids only), `inputs jsonb`, `status` (`queued`, `running`, `waiting`, `succeeded`, `failed`, `canceled`, `skipped`, `refused`), `handled bool`, `reason`, `dedupe_key`, `program_id`, `started_by`, `parent_run`, `replay_of`, `replay_from`, `origin_at` (when the oldest run above it began), `created_at`, `started_at`, `finished_at` |
| `run_steps` | `run_id`, `step`, `attempt`, `status` (`pending`, `running`, `waiting`, `succeeded`, `failed`, `skipped`, `canceled`), `key` (`wfr_…:<step>:<attempt>`), `handle jsonb` (program id or the kind's opaque handle), `outputs jsonb` (declared outputs, ≤ 16 KiB), `error`, `log_bytes`, `started_at`, `finished_at`; key `(run_id, step, attempt)` |
| `run_logs` | `run_id`, `step`, `attempt`, `seq`, `at`, `line` (redacted); at most 256 KiB per step attempt, then one `[truncated]` line |
| `buckets` | `id`, `workflow_id`, `trigger_idx`, `bucket_key`, `first_at`, `fire_at`, `held_until`, `last_event`, `fields jsonb`, `events int`, `state` (`open`, `held`, `fired`, `dropped`), `program_id` |
| `templates` | `id wft_…`, `workspace_id`, `name`, `audience text[]`, `document jsonb`, `created_by`, `created_at` (workspace templates; plugin templates come from the `FlowTemplates` slot) |

Indexes: `workflows (workspace_id, deleted_at)`; `triggers (kind)`, GIN `triggers (event_types)`, `triggers
(next_fire_at) where cron is not null`; `runs (workflow_id, created_at desc)`, `runs (workspace_id, status)`, unique
`runs (workflow_id, dedupe_key) where dedupe_key is not null`; unique `buckets (workflow_id, trigger_idx, bucket_key)
where state in ('open', 'held')`. Retention (`flows.prune`, daily): runs, steps and logs after 90 days (plan quota);
fired or dropped buckets after 7 days; versions are kept while their workflow exists (a run pins one). Events (outbox,
same transaction, audit row): `flows.saved`, `flows.paused`, `flows.resumed`, `flows.deleted`, `flows.run.started`,
`.step`, `.waiting`, `.succeeded`, `.failed`, `.canceled`, `.skipped` (fields `id, workflow, run, step, status,
attempt, at`; never inputs or outputs); topic `flows:<workspace>`. `wfl_`, `wfr_`, `wfh_`, `wft_` go into
`ObjectResolvers`.

## 5. Contracts (`crates/contracts/flow`, T1, package `ever-one-flow-api`)

```rust
pub mod doc;          // Document, Step, Edge, When, Trigger, Settings, Input; parse (JSON or YAML) → canonical bytes, hash
pub mod placeholder;  // parse "{{ ns.path }}", references(), resolve(&Scope) -> Result<Value, Unresolved>
pub mod condition;    // Condition tree; eval(&Scope) -> Result<bool, …>
pub mod validate;     // validate(doc, &dyn KindsView, &SaveContext) -> Vec<Problem>
pub struct StepKindSpec { id, owner, title, sentence /* "Deploy {on} at {with.commit}" */, inputs: fn() -> Value,
    outputs: &'static [Output { name, kind, description }], on: OnRule /* None | Resource(&[kinds]) | Node | Environment | Project */,
    permission: &'static str, undo: Option<&'static str>, cancellable: bool, timeout: Duration, max_timeout: Duration,
    fallback: bool }
pub enum Runner { Action { action: &'static str, input: fn(&StepInput) -> Value, follow: Follow /* Answer | Program */,
                           outputs: fn(&Value) -> Map<String, Value> },
                  Code(Arc<dyn StepRun>) }
#[async_trait] pub trait StepRun: Send + Sync {
    async fn check(&self, cx: &dyn CheckEnv, step: &StepDoc) -> Vec<Problem> { Vec::new() }   // save time
    async fn start(&self, cx: &dyn StepEnv, input: &StepInput) -> Result<Started, StepFault>;
    async fn poll(&self, cx: &dyn StepEnv, handle: &Value) -> Result<Polled, StepFault>;
    async fn cancel(&self, cx: &dyn StepEnv, handle: &Value) -> Result<(), StepFault>; }
pub struct StepInput { with: Value /* resolved */, on: Option<Target>, key: String, run: RunRef { workflow, run, step, attempt } }
pub enum Started { Done(Map<String, Value>), Running { handle: Value, poll_after: Duration } }
pub enum Polled { Running { poll_after: Duration }, Done(Map<String, Value>), Failed { reason: String, retryable: bool } }
pub enum StepFault { Transient(String), Permanent(String), Forbidden(String) }
#[async_trait] pub trait StepEnv: Send + Sync {          // implemented by `flows`; a kind never sees the pool
    async fn invoke(&self, action: &str, input: Value) -> Result<Value, OneError>;  // as Principal::Workflow
    async fn program(&self, id: &str) -> Result<Option<ProgramState>, OneError>;
    async fn signal(&self, id: &str, name: &str) -> Result<(), OneError>;
    fn log(&self, line: &str); fn now(&self) -> OffsetDateTime; fn workspace(&self) -> WorkspaceId; }
pub struct ProgramState { status: String, outcome: Option<Value>, reason: Option<String> }   // never the state
#[async_trait] pub trait CheckEnv: Send + Sync {         // save time: read actions as the saver
    async fn read(&self, action: &str, input: Value) -> Result<Value, OneError>; fn workspace(&self) -> WorkspaceId; }
pub struct FlowSteps;       // slot: register(spec, runner): an id is taken once, except over a `fallback` kind
pub struct TriggerKindSpec { id, owner, title, sentence, filter: fn() -> Value, fields: &'static [Output],
    source: TriggerSource /* Event { types } | Schedule | Manual | Webhook */, debounce: Duration, holdable: bool }
pub trait TriggerMatch: Send + Sync {
    fn workspace(&self, event: &Event) -> Option<WorkspaceId> { topic_workspace(event) }   // "<name>:<ws>"
    fn matches(&self, filter: &Value, event: &Event) -> Option<Fired { fields: Map, subject: Option<Subject>, bucket: String }>; }
pub struct FlowTriggers;    // slot: register(spec, matcher); event_types() for the consumer's `wants`
pub struct Subject { kind: SubjectKind /* Resource | Node | Environment | Project */, id: String }
#[async_trait] pub trait HoldProvider: Send + Sync {
    async fn held(&self, workspace: WorkspaceId, subject: &Subject, at: OffsetDateTime) -> Option<Hold { until, reason, by }>; }
pub struct Holds;           // slot: several providers; held when one says so; the latest `until` wins
pub struct Template { id, owner, title, audience: &'static [&'static str], description, document: &'static str }
pub struct FlowTemplates;   // slot
pub mod testing;            // ScriptedStep, ScriptedTrigger, ScriptedHold; the kind conformance kit (§9)
```

**Rules every kind follows** (checked by the conformance kit): `start` and an `Action` runner's action are idempotent
by `StepInput::key` (the same key twice makes one effect); `cancel` of a finished handle is a success; a kind with
`cancellable` stops the work it started; outputs match the declared names and kinds. An `Action` runner with
`Follow::Program` reads `program` from the action's answer, follows it with `StepEnv::program`, maps its outcome with
`outputs`, and cancels it by signalling `cancel`. Actions used by a runner accept `request_key`.

**`crates/core` (additive):** `Principal::Workflow { on_behalf_of: AccountId, workflow: String, run: String }`;
`account()` answers `on_behalf_of`; `tenancy`'s authoriser treats it like `Assistant` (the account's own role, never
more); the audit writer puts `{ workflow, run, step }` into the row's data (H52's columns take them when they are
built).

**Fakes.** Plugin `flow-steps-fake` (feature `plugin-flow-steps-fake`; on with `{"enabled": true}` or
`ONE_FLOW_FAKE=1`; never in production) registers fallback kinds `deploy`, `rollback`, `backup`, `restore`,
`restart`, `run_command` over `deploy-fake`'s `workload-fake` and a scripted backup store, each a small program that
records effects by key and records cancels; trigger `fake.event` (event type `fake.event`, topic
`flows-fake:<workspace>`); a scripted hold provider. `POST /v1/flow-steps-fake/script` (fail a kind N times, make it
slow, hold a subject until a time, emit a `fake.event`); `GET /v1/flow-steps-fake/effects` (effects and cancels by key).

## 6. The run program (`flows.run`)

Spec: kind `flows.run`, subject `wfl_…`, group `workflow` (conflict policy set per start, §7.3), `on_cancel: "cancel"`,
budgets 5 min (`call` 2 min, `poll` 1 min), hard deadline `settings.timeout`, `max_attempts` 10 for engine errors.
State holds references only: `{ run, version, current: { step, attempt, retry_at } | null, settled: { step: status },
fired: [edge index] }`; outputs and logs live in `run_steps` and `run_logs`.

| Label | Does | Commits |
|---|---|---|
| `start` | load the pinned version; every kind registered (else fail `needs_plugin:<owner>`); `authorize(Principal::Workflow, permission)` for every step (a refusal pauses the workflow `saver_lost_access` and ends the run `refused`); resolve inputs | run `running`, `run.started` |
| `next` | the ready set: a step is ready when one incoming edge fired and every incoming edge's source has settled; a step whose incoming edges all settled without firing is `skipped` (and so on down); the first ready step in topological order, ties by id; none left → `finish` | skipped rows |
| `call` | wait for `retry_at`; resolve placeholders (an output a skipped step never produced fails the step `placeholder_unresolved`); start the runner with key `wfr_…:<step>:<attempt>` (`if` evaluates here, `run_workflow` starts a child `flows.run` with `start_child`, depth ≤ 3, within seven days of the start of the oldest run above it (`replay_too_old`); `approve` parks for a `wake`) | `run_steps` `running` with the handle, or the result; `run.step` |
| `poll` | poll the handle (`Flow::sleep(poll_after)`, which re-runs `poll`); enforce the step's timeout (cancel the handle, fail `timeout`) | the result when it changes |
| `settle` | record the outcome; fire the out edges it selects (`success`/`failure` + `always`, or `true`/`false`); a failure with retries left → `attempt + 1`, `retry_at` = back-off, back to `call`; a failure with no `failure` or `always` edge ends the run: the rest is `skipped` | `run_steps`, `run.step` |
| `finish` | status `failed` when any step failed (with `handled` when every failure had an edge, D3), else `succeeded` | run final, `run.succeeded` or `run.failed`; `Flow::done` |
| `cancel` | the running step's runner `cancel` (a program-backed step: signal `cancel` to its program, whose own `on_cancel` stops the node work); the step and the run `canceled` | run `canceled` |

A crash anywhere resumes at the uncommitted label; the key makes the re-sent call the same call, so no step runs twice
(A-H61-3). Logs: a kind's `StepEnv::log` lines and the action's text answer pass through H09's `Redactor` built from
the workspace's secret values the step could see, then into `run_logs` (256 KiB per step attempt). **Replay**
(`flows.replay { run, from?, version: pinned | latest }`): a new run with the same trigger fields and inputs; steps
before `from` (default: the first failed step) are copied as `succeeded` with their outputs; `latest` is refused
(`replay_version_mismatch`) unless every step before `from` is byte-equal in the latest version; a replay whose
oldest run above (its original, its parent, theirs) began more than seven days ago is refused (`replay_too_old`),
when it is asked for and again when it starts. **Approvals**
(fallback until H23): `approve { permission (default flows:approve), plan_text }` parks the run `waiting`;
`flows.runs.approve { run, step, decision }` checks the approver holds that permission and is not the saver when
`with.not_saver` is set, records the decision, and signals `wake`.

## 7. Triggers

### 7.1 Event triggers as a durable consumer

Consumer `flows.triggers`: `wants(type)` = the event types of `FlowTriggers` (read per call; the slot is fixed after
boot). For one event:

1. `workspace` from the kind (default: the topic's `<name>:<workspace>`); none → ignored.
2. Trigger rows of active workflows of that workspace whose `event_types` contain the type (one indexed query).
3. Per row: `matches(filter, event)` → `Fired { fields, subject, bucket }` or nothing. `discovery`'s kinds answer
   nothing when `first_scan` is set (spec decision 8, H59 decision 17).
4. **Hold:** when the kind is holdable and `Holds::held(workspace, subject, now)` answers: `release` → the bucket is
   upserted `held` with `held_until`; `drop` → a run row `skipped` (reason `held`), no program.
5. **Debounce** `d` (the trigger's, else the kind's default): `d = 0` → `start_run` in this transaction with dedupe
   key `evt:<event id>:<idx>`. `d > 0` → upsert the `open` bucket for `(workflow, idx, bucket)`: a new bucket gets
   `fire_at = now + d` and starts program `flows.fire` (subject the bucket) in the same transaction; an open one gets
   the newer `fields` and `events + 1`. The window is fixed from the first event, so a steady stream still fires.
6. Commit. A re-delivered event finds its run (unique dedupe key) or its bucket, and changes nothing.

`flows.fire` labels: `wait` (`Flow::until(fire_at)` or `held_until`) → `fire` (lock the bucket; held now: `release`
waits again, polling the hold every 5 min when it has no end; `drop` marks it `dropped`; else `start_run` with dedupe
key `bkt:<bucket id>` and the bucket `fired`).

### 7.2 Schedule, webhook, manual

- **`schedule`** (`filter { cron, timezone }`; H19 decision 4's grammar, IANA zone, default UTC): job
  `flows.schedule_due` every minute takes due trigger rows `FOR UPDATE SKIP LOCKED` (every row due, at most 20 of a
  workspace at a time while another's wait, within 30 s of work),
  starts one run per
  row for the latest occurrence ≤ now (dedupe `cron:<idx>:<RFC 3339 UTC>`; missed earlier occurrences are counted in
  `trigger.fields.missed`, not run) and sets `next_fire_at`. The evaluator is `crates/contracts/schedule` (H19 plan §2).
- **`webhook`**: `POST /v1/hooks/flows/{wfh_…}` (root router, no session), body JSON ≤ 64 KiB, headers
  `X-Ever-Timestamp: <Unix seconds>` and `X-Ever-Signature-256: sha256=<hex HMAC of timestamp "." body>`, the time
  within 5 minutes (as the platform's deploy hooks; a signature over the body alone would let a request seen once be
  replayed at any later time); with `X-Ever-Delivery`, the HMAC is of
  `timestamp "." delivery "." body` (an unsigned delivery id would let a request seen once start a run
  under each new id); the keys listed in `filter.fields` become `trigger.body.<key>` (strings ≤ 1 KiB); dedupe by
  `X-Ever-Delivery` or the hash of what was signed, per hook (`hook:<hook>:<delivery>`); 60 per minute per hook, a
  repeated delivery and an unreadable body uncounted; ten failed proofs a minute from one address against one hook
  block its failing calls to it for 15 minutes, never a call whose proof holds. The secret is revealed once, after
  the save and after `flows.hooks.rotate`, to whoever made or rotated the hook.
- **`manual`**: `flows.run { workflow, inputs }` (`flows:run`): inputs checked against the document; under
  `skip_while_running` a busy workflow answers `409 already_running`.

### 7.3 `start_run` and concurrency

In the caller's transaction: workspace limit (active runs ≤ the setting `max_concurrent_runs`, default 5, from H24's
quota when it is built): over it, event and schedule runs are recorded `skipped` (`workspace_limit`) and a manual run
answers 429 (D5). Then by `settings.concurrency`: `queue` → `Starter::start` with `OnConflict::Queue`;
`skip_while_running` → an active run of the workflow records `skipped` (`running`), else start with `Refuse`;
`one_at_a_time` → signal `cancel` to the workflow's runs still `queued` (they end `canceled`, reason `superseded`), then
start with `Queue`. The run row and the program start commit together.

## 8. Two editors over one document (`packages/plugins/flows`)

**The list grammar** (what the list can show; `toList(doc) -> ListView | NotExpressible { reason }`):
`Main := Line+`, `Line := Step [IfFails: Chain] | If [True: Chain] [False: Chain]`, `Chain := Step*` with success
edges only. Allowed edges: main step i → i+1 (`success` or `always`); a main step → its failure chain's first step
(`failure`); chain step → next chain step (`success`); `if` → first step of each branch (`true`, `false`), and each
branch's last step (or the `if` itself for an empty branch) → the next main step. Anything else (two entries kept out
by validation, a second failure level, a join from a failure chain, two success edges from one step) is not
expressible: the list shows the document read-only with "Open on the canvas".

`fromList(view, base, branches)` rebuilds `steps` and `edges` from the view and keeps every other field of each step
from `base` by id (`timeout`, `retry`, `layout`; `with` and `on` only while the step keeps its kind); new steps get the
id `<kind>_<n>` (smallest free `n`). It refuses a step where its kind cannot go (`branches` says which kinds answer yes
or no): a step line or a chain step of such a kind, or an `if` line of another.
The list never writes `layout`. The canvas edits steps, edges and `layout` only. Both send the whole document to
`flows.save`, which stores the canonical form. **A-H61-8:** for every expressible fixture,
`canonical(fromList(toList(d), d)) == canonical(d)`, and loading then saving on the canvas without a change gives the
same bytes and `hash` (no new version).

**Screens** (spec 046 conventions: `StatusChip` with a new domain `run` (`queued`, `running`, `waiting`, `succeeded`,
`failed`, `canceled`, `skipped`, `refused`: one table in `packages/kit/ui/src/status-vocabulary.ts`) and the `step`
domain, which gains `pending`, `waiting` and `skipped` (a step's `running` shows as `active`, `succeeded` as `done`),
`DataTable`,
`FilterChips`, `EmptyState`, `ProblemState`, `CodeView`, `CopyAsCli`, `ConfirmByName`, `Sheet`; phone: sheets fill
the screen, 44 px targets, primary button in the bottom bar). Nav "Workflows" in the team section `activity` and the
project section `deliver` (filtered to the project). Routes `/flows`, `/flows/new`, `/flows/:id` (tabs List, Canvas,
Runs, Versions, Settings), `/flows/:id/runs/:run`, `/flows/runs`.

1. **Workflow list.** Columns: name, triggers (sentence chips), last run (chip, time), next run (schedules), state
   (active, paused, needs plugin), saved by; row menu: Run, Pause or Resume, Export, Delete (`ConfirmByName`).
   `FilterChips`: trigger kind, state, failing. Empty: "Automate an operation" with four template cards and "Start
   blank". `/flows/new` is the template gallery by audience; a template whose kinds are missing shows "needs plugin …"
   and cannot be chosen; choosing one asks its inputs, then opens the editor unsaved.
2. **List editor.** "When" lines (each trigger's sentence with chips; a chip opens a form generated from the kind's
   filter schema; "Add a trigger" lists `flows.kinds`, missing ones greyed). "Do" lines numbered, each the kind's
   sentence with chips for `on` and the main inputs; expanding a line shows the full form (generated from the input
   schema: string, number, boolean, enum, object, string arrays) and a placeholder menu that lists exactly the
   placeholders valid at that step. Under each line "If this fails:" with its chain and "Add". An `if` line is "If
   <condition builder>: … Otherwise: …". Move with up and down buttons or drag. Problems from `flows.validate`
   (debounced 500 ms) sit at the step they name. Save shows the version it makes and a `PlanPreview`-style summary of
   what changed (steps added, removed, edited).
3. **Canvas editor.** SVG, no new dependency: triggers on top, steps as cards (icon, title, one-line sentence), edges
   labelled ("if it fails" dashed, "always" grey, "yes"/"no"); a layered layout (longest path, then document order)
   for steps without `layout`, "Tidy" writes `layout` for all. Add from a palette (click or drag), connect by dragging
   from a card's port or with the card menu "Connect to…" (the keyboard path), select an edge to change `when` or remove
   it; the step form opens in a side sheet (the list editor's form). Under 640 px the canvas pans and zooms read-only
   and a tap opens the step sheet.
4. **Run page.** Header: workflow and pinned version (link), the trigger sentence with its fields (commit linked),
   started by, status, duration; Cancel, Replay from the failed step, Approve / Reject while waiting. Body: steps in run
   order with status, attempts and durations; tab "Graph" shows the canvas with states; a selected step shows its
   resolved inputs (references shown as references), outputs, logs (`CodeView`, live, "truncated at 256 KiB"), the
   action it called and the program it followed (link to the operation). Live on `flows:<workspace>`, 5 s poll
   fallback.

## 9. CLI and MCP

`ever-one flows list|show <wfl> [--version N] [--yaml]|validate <file>|apply <file> [--paused]|export <wfl> [--yaml]|
import <file>|run <wfl> [--input NAME=value]… [--wait]|runs [<wfl>] [--failed]|logs <wfr> [--step S] [--follow]|cancel
<wfr>|replay <wfr> [--from STEP] [--latest]|approve <wfr> --step S [--reject]|pause|resume <wfl>|kinds [--json]|
templates`. `apply` creates or updates by the document's `name` within the scope (`--id` to name it); files are JSON or
YAML (`yaml-rust2`, already in `Cargo.lock`), stored canonical. **MCP:** the actions are the tools (`flows__save`,
`flows__validate`, `flows__run`, `flows__runs__get`, `flows__kinds`, …); `flows.kinds` gives agents the schemas they
need to write a valid document; `save`, `run`, `cancel`, `replay`, `delete` are confirmed by the assistant.

## 10. What H61 needs from other specs

| Need | Spec | Stand-in |
|---|---|---|
| Programs, groups, signals, children, harness | H02 | — |
| Action layer and `invoke` | core | — |
| A principal for a saved automation | core, H23, H52 | `Principal::Workflow` (phase 1) |
| Durable consumers, outbox events | plugin-api, db | — |
| Cron grammar and time zones | H19 | `crates/contracts/schedule`, with H19's API |
| Push events | H08 | — |
| Discovery events; verbs on adopted things | H59 phases 2 and 4 | adopted steps in phase 6, with H59 phase 4 |
| Deploy, rollback (code and data), `deployment.finished` | H10 and an addition to it (§14) | `flow-steps-fake` fallbacks |
| Backup, restore, `backup.failed` | H15 | fakes |
| Monitors, `service.*`, `node.disk_full`, `check` on a monitor | H16 | `fake.event`; `check` probes itself |
| Notification channels | H17 | `notify` fallback to the inbox |
| Approvals with role rules | H23 | `approve` fallback (`flows:approve`) |
| Operator proposals | H52 | kind absent: templates show "needs plugin" |
| Maintenance mode | a later maintenance plugin | `Holds` slot; scripted hold |
| Run a command in a resource | H18, H19 | fake |
| Restart and other verbs on managed resources | H05 | fake |
| Promote, copy data | H49 | absent |
| Members to notify | teams | — |
| Redactor, public outbound client | H09, `crates/outbound` | — |
| Quotas | H24 | plugin settings: 5 concurrent runs, 50 steps |

## 11. Phases

| Phase | Content | Needs |
|---|---|---|
| 1 | contract `flow` (document, canonical, placeholders, conditions, validator, slots, testing kit, JSON Schema); `Principal::Workflow` | existing code only |
| 2 | plugin `flows`: definitions (save, validate, versions, get, list, pause, delete, export, import, kinds, templates list), save-time checks, REST, events; `flow-steps-fake` | phase 1 |
| 3 | runs: `flows.run`, manual run, cancel, replay, retries, timeouts, logs, `if`, `run_workflow`, `approve`; plugin `flow-steps-core` (`check`, `wait`, `notify`, `http_request`) | phase 2 |
| 4 | triggers: consumer, buckets and `flows.fire`, holds, concurrency, limits, `schedule` (with `crates/contracts/schedule`), `webhook`; `push` in `sources`; `discovery.item.found|gone` and `certificate.expiring` in `discovery` | phase 3 |
| 5 | console (list, list editor, canvas, run page, templates), CLI, docs `docs/platform/workflows.md` | phase 4 |
| 6 | templates; adopted-thing steps in `discovery`; plugin-off proof | phase 5; H59 phase 4 for `discovery.act` |
| 7 | owners as they are built: H10, H15, H16, H17, H23, H52, H49, H18/H19, H04, a maintenance plugin | each spec |

## 12. Tests

- **Phase 1:** every validation code on a fixture that fails it and a control that passes (A-H61-1); canonical form is
  stable under key reordering and whitespace (control: a changed value changes the hash); placeholder references are
  parsed linearly (a 256 KiB document validates in under 50 ms); conditions on a truth table; the TypeScript
  canonicaliser test later reads the same fixtures. `Principal::Workflow` is authorised exactly as its account
  (control: an account without the permission is refused through it).
- **Phase 2 (real Postgres):** save makes version 1, an equal save makes none, a changed one version 2; A-H61-6, save
  half: a viewer-with-`flows:write` who lacks `backups:run` cannot save a `backup` step (control: an admin can);
  `kind.unknown` names the owner; tenancy 404s; export → import gives the same hash.
- **Phase 3:** A-H61-2: scenario 1 on `flow-steps-fake` + `workload-fake` + a scripted check: the success path, and the
  failure path ending `failed` with `handled`, one rollback effect with `data: true` and one inbox notification;
  A-H61-3: `ProgramHarness` crash at every label × `BeforeStep`, `BeforeCommit`, `AfterCommit` ends at the same result
  with one effect per step key (control: with a fault that drops the key, a duplicate effect is detected); A-H61-4:
  cancel while `deploy` runs → the fake records one cancel at the target (control: cancelling a finished run records
  none); timeouts, retries with back-off, a run never exceeds its saver's rights (A-H61-6, run half: the saver is
  demoted, the next run ends `refused` and the workflow pauses); logs are redacted (a step logs a variable's value:
  stored as `[redacted:NAME]`; control: a non-secret value is stored as is) and capped at 256 KiB.
- **Phase 4:** A-H61-5: one `fake.event` fires one run after the debounce, ten within the window fire one, a second
  delivery of an event fires nothing; `queue`, `one_at_a_time` and `skip_while_running` on bursts; a held subject:
  `release` fires once at the hold's end, `drop` records `skipped` (control: outside the hold the event fires at once);
  a first-scan `discovery.item.found` fires nothing (control: a later scan's does); `schedule` fires each occurrence
  once across two workers and counts missed ones; `webhook` refuses a bad signature (control: a good one starts a run).
- **Phase 5:** A-H61-8: the round trip over the fixture corpus in `packages/plugins/flows` (vitest) and the Rust/TS
  canonical agreement; browser checks of list, list editor, canvas and run page at 1470×695 and 390 px, light and dark,
  axe and keyboard-only (connect two steps without a mouse); CLI and MCP parity with REST (same versions and runs).
- **Phase 6:** A-H61-7: build with `flow-steps-fake` (or the owning plugin) off: green; a stored document using its
  kinds is listed `needs_plugin` and `flows.run` refuses it (control: with the plugin on it runs); A-H61-9: a `restart`
  step on an adopted Compose service saves and runs through `discovery.act`; a `reload` on an adopted thing whose source
  lacks the verb is refused at save with `verb.unsupported` (control: a managed resource's `restart` saves).

## 13. Deviations proposed

| # | Spec text | Problem | Proposal |
|---|---|---|---|
| D1 | Decision 12's action list | No way to remove a workflow, read old versions, answer an approval, list templates or rotate a webhook secret. | Add `flows.delete` (soft), `flows.versions.list|get`, `flows.templates.list`, `flows.runs.approve`, `flows.hooks.rotate`, permission `flows:approve` (H49 already uses it). Additive. |
| D2 | Step names with spaces (`run command`, `http request`, `ask the operator`, `run workflow`, `copy data`) | Kind ids are document keys and must be stable identifiers. | `run_command`, `http_request`, `ask_operator`, `run_workflow`, `copy_data`; titles keep the words. |
| D3 | Decision 6: "on failure edges are ordinary edges" | A run whose check failed and was rolled back would read `succeeded`. | A run is `failed` when any step failed; `handled: true` when every failure had an edge. |
| D4 | Decision 7: runs act "as the workflow" | A run needs a principal that carries both the saver's rights and the workflow. | `Principal::Workflow { on_behalf_of, workflow, run }` in `crates/core` (additive; the authoriser treats it as its account). |
| D5 | Decision 9: concurrent runs per workspace | Queueing past a workspace limit would make a stuck run block every workflow. | Over the limit, event and schedule runs are recorded `skipped` (`workspace_limit`); a manual run answers 429. |

## 14. Additions to other specs (additive)

| Spec | Addition |
|---|---|
| core, H23, H52 | `Principal::Workflow`; the authoriser treats it as its account; audit data carries `{ workflow, run, step }` and H52's provenance columns take them |
| H49 | Flows are `ever-flow/v1` documents in H61's `flows` plugin: ids `wfl_`/`wfr_` (not `flw_`/`frn_`), contract `crates/contracts/flow` with `FlowSteps` (not `crates/contracts/flows`/`StepKinds`), `edges` (not `needs[]`), `{{ inputs.x }}` and `{{ steps.<id>.<output> }}` (not `${{ params.x }}`), `flows.replay` (not `flows.runs.retry`), `flows.save` (not `create`/`update`); H49 keeps `flows.bind`, `promote`, `copy_data`, `sync`, gates and may add concurrency `supersede` |
| H19 | `crates/contracts/schedule` with H19 plan §2's API serves both specs; its vector files are H19's |
| H08 | `sources` registers trigger `push` (filter `resource`, `branch` glob, `paths` globs; fields `commit`, `commit_short`, `branch`, `ref`, `resource`, `project`, `environment`; bucket = commit) and `tag` |
| H59 | `discovery` registers triggers `discovery.item.found|gone` (nothing on `first_scan`) and `certificate.expiring` (`days` filter; from the certificate note), and step kinds `restart`, `start`, `stop`, `reload` for `adopted` resources through `discovery.act`, refusing at save a verb the item's source lacks |
| H10 | `deployments` registers `deploy` (output `address`, `release`), `rollback` (`data: true` rolls back the data too) and trigger `deployment.finished` (`outcome` filter); its actions accept `request_key` |
| H15 | `backups` registers `backup`, `restore` and trigger `backup.failed` |
| H16 | triggers `service.down`, `service.crash_loop`, `monitor.down`, `monitor.up`, `node.disk_full`; `check` gains `monitor: <id>` |
| H17 | a `notify` with channels replaces the inbox fallback |
| H23 | `approve` through `ActionApprovals` replaces the fallback; role selectors |
| H52 | step `ask_operator` (opens a proposal, never applies one); `agent_task` reserved (Q-H61-2) |
| A maintenance plugin (later) | provides a `Holds` provider for maintenance mode; steps `install_updates`, `reboot`, `enter_maintenance`; triggers `updates.security_pending`, `reboot.required` |
| H04 | `compute` registers trigger `node.offline` (link lost longer than a filter's duration) |
| H18, H19 | step `run_command` (in a resource, H18's audit; H19's run and cancel commands) |
| H24 | quotas `flows.steps`, `flows.concurrent_runs`, `flows.history_days` |
| H25 | nav "Workflows" in the team section `activity` and the project section `deliver`; status vocabulary: a domain `run` and the `step` states `pending`, `waiting`, `skipped` |
