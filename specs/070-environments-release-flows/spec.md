# Spec H49: Environments and release flows — a child environment with its parent's sanitised data, previews under control, releases as a graph with gates, and nothing deleted for good by accident

**Parents:** [H10](../031-releases-deployments/spec.md), [H12](../033-preview-environments/spec.md),
[H15](../036-backups-restore/spec.md), [H19](../040-jobs/spec.md), [H01](../022-resource-model/spec.md),
[H02](../023-durable-programs/spec.md), [H23](../044-access-control/spec.md), [H29](../050-postgres-ha-pitr/spec.md),
[H38](../059-autoscaling-scale-to-zero/spec.md) (the schedule object), [H48](../069-developer-experience/spec.md)
(change sets as plans, `ConfigSections`); the H49 row of the [README](../hosting/README.md).

---

## 1. What this adds

H12 gives a pull request a preview and H10 gives a resource one pipeline. H49 adds what teams ask for next: real data
in non-production, safely; previews that start, pause and end by rule; a release that is a sequence with gates; hooks
on an environment's life; a safe place to debug; and a way back from a wrong delete.

| Piece | Where |
|---|---|
| **Environment data sync**: parent and child environments, data modes per resource, sanitisers, sync down, lineage; branch environments and merge-up | new plugin `envsync` (`p_envsync`); contract `crates/contracts/envsync` (slot `DataCopies`) |
| **Preview controls**: more triggers, naming, schedule, teardown, stacked and cross-repository previews, placement rules, a cap per preview | `previews` (H12's plugin, grown) |
| **Release flows**: a graph of steps with triggers, parameters, templates, a run view, retry from a step | new plugin `flows` (`p_flows`); contract `crates/contracts/flows` (slot `StepKinds`) |
| **Deploy gates**: source checks, skip markers, freezes, external checks, one "why is it waiting" answer | new plugin `gates` (`p_gates`); slot `DeployHolds` in `crates/contracts/deploy` |
| **Lifecycle jobs** whose declared outputs become variables | new plugin `lifecycle` (`p_lifecycle`); slot `DeployHooks` |
| **Ephemeral debug instances** | new plugin `debugbox` (`p_debugbox`); `RunRequest.hold` (H19's type, additive) |
| **Soft delete** with a restore window for environments and data resources | `resources` (H01's plugin, grown); kind hooks `park` / `unpark` |
| **Image update policies** for image-sourced resources | new plugin `updates` (`p_updates`) |

## 2. User scenarios

1. **Yesterday's production data, sanitised (P1).** `ever-one env create qa --from production --data
   db=backup` restores last night's backup into a quarantined instance, runs `anonymise.sql`, checks its assertions and
   only then gives `qa` its credentials; the page shows "production, 02:00, sanitised". A preview does the same.
2. **A branch environment (P1).** Branch `release/2.4` gets its own environment with a fork of staging's database;
   merging the branch promotes its releases to staging without a rebuild.
3. **A preview by label, paused at night (P1).** Label `preview` creates one; outside 08:00–19:00 it is paused; closing
   the pull request keeps it 2 hours, then removes it after its cleanup job has deregistered a callback URL.
4. **Staging, then production with approval (P1).** A flow builds once, deploys staging, waits for a check, asks for
   an approval, backs up the production database, promotes and notifies; a failed backup is retried from that step.
5. **Deploys wait for CI (P1).** A push is `waiting_checks` until `ci/test` succeeds; a failed check skips it.
6. **A debug copy (P2).** `ever-one debug api` opens a shell in a copy of the release: no traffic, gone after an hour.
7. **An agent deletes a database (P1).** The delete parks it; "Restore" within 7 days returns it with its data and URL.
   *Tests:* each scenario is an e2e on fakes (`vcs-fake`, `workload-fake`, engine and copier fakes, a fake clock).

## 3. Decisions

### 3.1 Ownership

1. **Six new plugins, no edge between them:** `envsync` (`esr_` sync run), `flows` (`flw_` flow, `frn_` run, `fhk_`
   hook), `gates` (`frz_` freeze, `xck_` external check), `lifecycle` (`lch_` hook, `lcr_` run), `debugbox` (`dbx_`),
   `updates` (`upd_`). Preview controls grow `previews` (H12); soft delete grows `resources` (H01). No `token_prefixes`.
2. **Nothing here runs a rollout, a copy or a job itself.** Rollouts are H10's pipeline (`DeployRequests`), copies are
   the owning plugin's programs behind `DataCopies`, jobs are H19 runs (`WorkloadTarget::run`). H49 decides when and
   in what order.
3. **Every setting of this spec is a section of H48's project file** (`ConfigSections`: `envsync`, `previews`,
   `flows`, `gates`, `lifecycle`, `updates`) and every change of one is a change-set op (H52).

### 3.2 Environment data sync

4. **Parent and child.** `p_resources.environments` gains `parent_id`, `branch`, `expires_at`. `environments.create {
   name, parent, inherit: config | config+data, data{resource → mode}, ttl_hours? }` clones each parent resource (H01
   decision 8a: spec, placement hints, references), copies environment-scoped plain variables and references, and
   starts `envsync.sync` for the data. The parent can be changed later; lineage keeps the history.
5. **Data modes** per data resource (default first). H12 decision 15's modes and H44 decision 15's preview modes are
   served by the same copiers, so there is one code path:

   | Kind | Modes | Through |
   |---|---|---|
   | `database` | `empty` (then the seed hook), `backup` (the latest verified backup; one is taken when none is younger than 24 h), `fork` (H29, where the engine and target support it; optional point in time), `shared` (the parent's instance with a read-only role; never a protected parent) | H14, H15 restore to a new resource, H29 `databases.fork` |
   | `volume` | `empty`, `copy` | H13 `volumes.clone` |
   | H44 stores | H44 decision 15's table: `fresh`, `copy`, `shared` (queues and workflows always `fresh`; mail `sandbox`) | H44's per-store hook |
   | bucket (H34) | `empty`, `copy` | H34 |

6. **Slot `DataCopies`** (`crates/contracts/envsync`): each data-bearing kind registers a `DataCopier { modes(),
   estimate(source) → { bytes, seconds }, copy(source, into, mode, point) → Staged, release(staged), replace(target,
   staged) }`. A copy is always **staged in quarantine**: no credentials issued, no route, no network but One's helper.
7. **Sanitisers** are declared on the **source** environment, per resource, so every child gets them:
   `envsync.sanitize.<resource>[]` of `{ kind: sql, scripts[], assert[] }` (run in order with the owner role on the
   staged copy; an `assert` is a query that must return no row) or `{ kind: job, image | process, command, timeout }`
   (an H19 run with the staged copy as `TARGET_URL` and a read-only snapshot of the parent's data as
   `SOURCE_URL`; no other network). A failure or a failed assertion destroys the staged copy.
8. **Enforced for protected parents.** `backup`, `fork` and `copy` from a protected environment (production by default)
   need `envsync.allow_from_protected: true` (an owner's, audited; H12's `allow_production_data` stays honoured for
   previews) **and** at least one sanitiser on every copied resource; `shared` from a protected parent is always
   refused. Untrusted previews never get copied data (H12 decision 11).
9. **Sync down.** `envsync.sync { environment, from (default the parent), resources[], what: config | data | both }`.
   *Config* is the diff parent → child as a change set (rows New, Edited, Removed) that a person applies. *Data*
   replaces the child's data: stage → sanitise → `replace` (H15's restore in place with an undo backup of the child,
   or H29's endpoint swap) while the child's dependents are held stopped (H38 hold); it needs a typed confirmation.
10. **What never syncs:** secret values (the child gets the names as unset, unless `inherit_secrets` by a holder of
    `secrets:manage` on both, audited, and never from a protected parent without an owner); variables marked
    `inherit: false`; deploy-hook, bypass and API tokens; webhook secrets (regenerated); custom domains and
    certificates (the child gets generated hosts); in-flight queue messages. A child's scheduled jobs start suspended.
11. **Limits and cost.** `envsync.limits { copy_max_gib: 50, total_max_gib: 200, max_minutes: 120, children_per_parent:
    10 }`; one sync per source at a time, read from a backup whenever one exists so the source primary is not loaded.
    The plan shows bytes, time and, on Ever-managed capacity, the monthly storage cost; over a limit it is refused
    by name (`on_oversize: empty` falls back).
12. **Lineage.** `p_envsync.lineage` per resource: source resource and environment, mode, source point (backup id,
    timestamp or position), sanitisers with their hashes, when, by whom; shown on the environment and resource pages.

### 3.3 Branch-style environments

13. **An environment bound to a branch:** `environments.create { branch, parent }`, or automatically for branches
    matching `envsync.branches[]` (`release/*`). Each resource's source binding is rebound to that branch (H08), so
    pushes deploy there. A Zero project's `ever.yml` `environments.<name>.branches` globs map to the same field.
14. **Preview or branch environment:**

    | | Preview (H12) | Branch environment |
    |---|---|---|
    | Lives in | the one `preview` environment, as per-ref instances | its own environment row with `parent_id` and `branch` |
    | Lifetime | pull-request close, idle 7 days, 30 days at most | until deleted, or 14 days after the branch is deleted (`on_branch_delete: keep \| delete`) |
    | Variables, protection, approvals | the preview scope and defaults | its own scope and settings |
    | Data | per-ref modes | decision 5's modes, sync down at any time |
    | Ends in | destroy | merge = promote |

15. **Merge = promote.** When the branch merges into the parent's branch, `envsync.merge_up` (a) proposes the config
    diff child → parent as a change set and (b) promotes each resource whose release was built from a tree equal to
    the merge commit's (H10 decision 19, no rebuild); otherwise, or when H10 refuses a differing build-time variable,
    the parent builds from the merge commit as usual. `merge: promote | build | off`.
16. **After the merge** the child is kept (created by hand) or paused and deleted after 7 days (created by pattern).
    `ttl_hours` on any environment deletes it at expiry (H52's cloned environments use it).

### 3.4 Preview controls beyond H12

| # | Decision |
|---|---|
| 17 | **Triggers** (`previews.triggers`, each off by default; H12's pull-request and branch triggers stay): **label** (adding one of `labels[]` creates, removing it destroys or keeps per `on_unlabel`); **comment** (`/ever preview [create \| destroy \| redeploy \| extend \| sync]` by an account with write permission, verified through the provider); **tag** (`tags: ["v*-rc*"]` → a `tag:` preview ended by its lifetime); **checks** (`checks { require[], on: success }`: create or update only after the named checks pass on the head commit, read through decision 38); **schedule** (`{ cron, timezone, ref, name }`, at most one per 10 minutes, rebuilds a named preview); **webhook** (`POST /v1/hooks/preview/{hook}` with `{ name \| ref, action, image?, variables{} }`, authenticated like H10's deploy hooks: no secret in the URL). |
| 18 | **Naming.** `previews.naming: "{pr}"` (default), `"{branch}"`, `"{branch}-{sha7}"`, `"{tag}"`, `"{words}"` or a mix of those tokens; the name becomes the `ref_key` suffix and, through spec 012's algorithm, the host label. Two triggers that resolve to one name update one preview. Pull-request metadata stays data (H12 decision 12). |
| 19 | **Active hours and pause** reuse H38's schedule object: `previews.schedule { active_hours, auto_pause_idle_hours, on_request }` is written as the schedule of the project's `preview` environment (H38 decision 32); `previews.pin { preview, hours }` is an H38 hold on its instances. H49 defines no schedule type. |
| 20 | **Teardown.** `previews.teardown { on_close: destroy \| keep_hours N, on_merge: destroy \| keep_hours N }` (default destroy; a grace period keeps the URL for a reviewer); lifecycle hooks `preview.destroying` (decision 44) run first; a seed with `when: created` never reruns. |
| 21 | **Stacked pull requests** (`previews.stacked: true`). A pull request whose base branch is the head of another open pull request with a preview gets a preview **based on that preview**: its configuration overrides and its data modes resolve against the lower preview (a fork or copy of its database within decision 11's limits, else `empty`). Depth ≤ 5; when the lower one merges, the upper one's base returns to the template without a data reset. The comment shows the chain. |
| 22 | **Cross-repository previews** (`previews.match_branches: true`). In a project whose resources come from several repositories, a pull request on branch `b` builds every other resource from its own repository's branch `b` when that exists, else from the template's branch. Pull requests of several repositories with one branch name join one preview group (each gets the comment); the group is as trusted as its least trusted member. |
| 23 | **Another target.** `previews.placement_rules[] { match { labels[] \| branch \| kind }, target, pool? }` send previews, or only their databases, to a target other than the template's; no match → H12 decision 4's default. Placement validation is H03's. |
| 24 | **A cap per preview.** `previews.cap_per_preview { usd?, hours? }` counts that preview's machine time (H24 usage `preview:<ref>`; instance-hours on a workspace's own targets). At the cap it is paused and marked `limited`; `previews.extend_cap` lifts it. H12's project budget still applies above. |
| 25 | **Focused previews** (`previews.focus: true`): only resources whose watch paths (H08 decision 20) the pull request touches, plus those that reference them (H09), get instances; the rest are `skipped` in the comment with "deploy anyway" and resolve to the preview base (H12 decision 5). A skipped resource with no base is included. |
| 26 | **Fork pull requests keep H12's trust rules** in every trigger above: no secret, no copied data, no comment command from a read-only account. The preview page and deployment log list the **names** of the variables withheld. |

### 3.5 Release flows

27. **A flow** is a versioned document: `{ name, scope: project | resource | workspace, triggers[], params[], steps[],
    concurrency: queue | supersede | parallel }`; a step is `{ id, kind, needs[], with{}, when?, on_failure: fail |
    continue, timeout }`. Steps form a directed acyclic graph; at most 50 steps, 5 running in parallel.
28. **Step kinds** (slot `StepKinds`; each registers a schema, a plan and a start that returns a waitable handle):

    | Kind | Does | Through |
    |---|---|---|
    | `build` | builds a resource at a ref; output `release` | H10 pipeline to `release`, H11 |
    | `deploy`, `promote` | deploys a release to an environment; copies a release from one environment to the next | `DeployRequests`; H10 decision 19 |
    | `job`, `migrate` | a one-off run in a resource's image; `migrate` runs a named release command and tells the following `deploy` to skip it | H19 runs; H10 decision 12 |
    | `backup` | runs a backup and waits for its proof | H15 `backups.run`, `BackupProofs` |
    | `approve` | N approvals from a selector, with a timeout | H23 `ActionApprovals` (`flows.approve`) |
    | `wait` | a condition: `metric` (an H16 query against a threshold for a duration), `time` (a duration, or until a `MaintenanceWindow` opens), `check` (source checks of a commit, an uptime check, a resource phase, an HTTP probe) | H16, H01, decision 38 |
    | `traffic` | sets weights, promotes or rolls back a split | H40 `traffic.set\|promote\|rollback` |
    | `notify`, `webhook` | sends a message; calls a URL (secret references in headers) and optionally waits for a signed callback at `/v1/hooks/flows/{run}/{step}` | H17; `crates/outbound` |
    | `sync`, `flow` | a data sync (decision 9); a child flow (depth ≤ 3) | `envsync`; `flows` |

29. **Values.** `${{ params.x }}` and `${{ steps.<id>.outputs.<name> }}` in H09's expression grammar, evaluated by One;
    no user code runs in the engine. Parameters are typed (`string`, `number`, `boolean`, `enum`, `ref`, `resource`,
    `environment`), never secrets.
30. **Triggers:** `manual` (with parameters), `push` and `tag` (patterns over `source.changed`), `deployment` (a
    resource reached `ready` in an environment), `schedule` (H19's cron contract), `hook` (`POST /v1/hooks/flow/{hook}`,
    H10's authentication, allow-listed body keys become parameters), `api`.
31. **Execution.** One H02 program `flows.run` per run, pinned to the flow version; each step is a child program or a
    wait; state per step in `p_flows.steps`. `flows.runs.plan` lists what each step would do before anything starts.
32. **Identity.** A flow runs as itself, with the rights its last editor held when saving (the editor must hold every
    step's permission in scope; checked at save, audited as "flow X, saved by Y"). An editor who loses access pauses
    the flow. A manual start also needs `flows:run`.
33. **Relation to H10.** The default flow is H10's pipeline, per resource, unchanged. `flows.bind { flow, to: resource |
    environment | project, on: push | tag | image }` replaces the *trigger*: H10's consumers ask slot `DeployRouting`
    and start the flow instead of a pipeline. Each `deploy` step still runs H10's pipeline, so approvals, release
    commands, verification and rollback stay H10's. With `enforce: true` a direct deploy of a bound resource is
    refused (`flow_required`), except rollback, restart and stop.
34. **Approvals.** An `approve` step's approvals are copied to a following deployment when they satisfy that
    environment's H23 rule (the rule H52 decision 16 uses); otherwise the deployment waits as usual.
35. **Retry from a failed step.** `flows.runs.retry { run, from }` starts a new attempt of the same run: finished
    steps keep their outputs, the named step and everything after it run again; refused when the flow version
    changed or an upstream artefact is gone. `cancel` stops waits and cancels child programs.
36. **Templates** (documents in `crates/plugins/flows/templates/`): `staging-then-production` (scenario 4),
    `backup-migrate-deploy`, `canary` (10 % → metric wait → 50 % → promote), `promote-on-tag`, `nightly-update`
    (workspace scope: backup, update in two waves by label, prune).
37. **The run view** (console): the graph with live state per step, each step's logs and outputs, Approve, Retry
    from here, Cancel; the list of runs per flow with trigger and duration.

### 3.6 Deploy gates

| # | Decision |
|---|---|
| 38 | **Source checks.** `VcsProvider::commit_checks(repo, sha) → [{ name, kind: status \| check \| pipeline, state: pending \| success \| failure \| neutral \| skipped \| cancelled, url }]` (additive, default `Unsupported`; all four host kinds) and event `source.checks_changed` from their webhooks, with a 60 s poll while something waits. One's own statuses (`ever/*`) are never counted. |
| 39 | **The checks gate.** `deploy.gates.checks { mode: off \| all \| required[], timeout_minutes: 120, on_failure: skip \| block, on_timeout: skip \| deploy, grace_minutes: 5 }` per resource (default from the environment). A push or tag deployment is `waiting_checks` (a new status) until the checks succeed (`neutral` and `skipped` count as success); failure ends it `skipped` with the check's name; with `all` and no check reported within the grace it passes. A newer commit supersedes a waiting one (H10 decision 9). |
| 40 | **Slot `DeployHolds`** (`crates/contracts/deploy`): `evaluate(DeployContext) → Pass \| Wait { reason, until?, recheck } \| Skip { reason } \| Block { problem }`, asked by H10's `admit` step and re-asked on a signal; no provider means `Pass`. `gates` is its first provider; H10's `DeployGates` (billing) is untouched. |
| 41 | **Skip markers.** H08 decision 20's markers in commit messages stay. H49 adds pull-request **titles**: a title with `[skip preview]` gets no preview; when a pushed head commit is the merge of a pull request whose title holds a deploy marker, the deployment is `skipped` (`pull_request_for_commit`, additive). `deploy.gates.require_marker` inverts the rule (deploy only with `[deploy]`). |
| 42 | **Freezes.** `p_gates.freezes { scope: workspace \| project \| environment, starts_at, ends_at \| windows[] (MaintenanceWindow), reason, on_freeze: wait \| skip }` beside H10's deploy windows. During a freeze automatic deployments wait or skip; a manual one needs `gates:manage` and a reason (`gates.override`, audited, event `deploy.freeze_overridden`); rollback, restart and stop are never held (H10 decision 11). |
| 43 | **External checks, approvals, the answer.** `deploy.gates.external[] { name, timeout_minutes }` holds a built release in H10's `artefacts` step until `gates.checks.report { deployment, name, state }` arrives from a deploy token (a provider of H30's `ArtefactChecks`). Required approvals per environment stay H23's rules through `DeployApprovals`. `gates.explain { resource }` lists every gate with its state: one answer to "why is it waiting". |

### 3.7 Lifecycle jobs

44. **A hook** binds a job to an event: `{ name, event, environment? (all when absent), job { process | image,
    command, env, timeout: 900, retries: 0 }, outputs[] { name, as?, sensitive }, on_failure, order }`.

    | Event | When | A failure |
    |---|---|---|
    | `deploy.before`, `deploy.after` | in H10's `pre_deploy` after its commands; after `post_deploy` | aborts the deployment; recorded (`fail` rolls back) |
    | `deploy.failed` | a pipeline ended `error` or `rolled_back` | recorded |
    | `environment.created` | resources exist, before their first deployments | stops creation with the reason |
    | `environment.started`, `environment.stopped` | after an H38 resume; before a pause completes (≤ 5 min) | recorded |
    | `environment.deleted` | at **purge** (decision 56), before anything is destroyed | decision 47 |
    | `preview.created`, `preview.destroying` | per preview group (H12), with the ref in its variables | as for environments |

45. **How it runs.** `lifecycle` fills slot `DeployHooks` (`before`, `after`, `failed` → run requests) that H10's steps
    call, and consumes environment and preview events for the rest. Each run is an H19 run in the environment's
    network with its variables, as program `lifecycle.run`; `lifecycle.hooks.run` forces one without changing state.
46. **Outputs become variables.** The job writes `$EVER_ONE_OUTPUT_FILE` (a 64 KiB tmpfs file): `{ "NAME": { "value":
    "…", "sensitive": false } }`. Only **declared** names are taken (others are ignored with a warning; a missing one
    fails the run). Each becomes an environment-scoped H09 variable `as` (default `NAME`) with origin
    `lifecycle:<hook>`: read-only for people, `secret` when declared or reported sensitive (the file may raise, never
    lower), never logged. A changed value is configuration drift (H09 decision 23).
47. **Cleanup guarantee.** `environment.deleted` hooks run at least once with the outputs of `environment.created`
    still set. While one fails the environment stays `deleting` with condition `CleanupPending` and event
    `lifecycle.cleanup_failed`; a person retries or forces (audited). Previews proceed after 3 failed attempts and say
    so in the pull-request comment (`on_cleanup_failure: proceed | block`).

### 3.8 Ephemeral debug instances

| # | Decision |
|---|---|
| 48 | **What it is.** `debugbox.create { resource, release? (the current one), process?, command?, ttl_minutes: 60 (≤ 1,440), volumes: read-only \| none, network: environment \| none }` starts one copy of that release: the same image digest, resolved configuration, secrets delivery, isolation level and environment network, **no start command** (`RunRequest.hold`: the agent starts a small static hold binary it mounts; a Job with the same binary on clusters) or the given `command`. |
| 49 | **No traffic.** It is in no route, upstream set, internal name or replica count, has no probes, is ignored by autoscaling, and does not wake a sleeping resource. A volume is mounted read-only (read-write only for a volume declared shared). |
| 50 | **Access.** `ever-one debug <resource>` creates one and attaches through H18 (`exec`; H18's `debug` session kind for images without a shell). It needs `debugbox:exec` and H18's terminal permission on the resource; on a protected environment also `debugbox:manage` and `ActionApprovals` (`debugbox.create`). Class `exec` for agents. |
| 51 | **Lifetime and audit.** Deleted at its time-to-live, or 10 minutes after the last session closes; at most 1 per person per resource and 3 per environment. Create, attach and delete are audit rows; H18's recording policy applies; `debug.instance_created` is a `security` event on a protected environment. Its time is ordinary workload time (H24). |

### 3.9 Soft delete with a restore window

| # | Decision |
|---|---|
| 52 | **A delete parks, it does not destroy.** H01 decision 11's tombstone becomes exact: for the window the resource is **parked** by its kind's `park` hook (processes stopped, routes removed with hosts reserved, data, backups and archives intact, jobs suspended, keys disabled) and `resources.restore` unparks it with the same id, data and hosts. This holds on every surface, for people, tokens and agents alike. |
| 53 | **Environments too.** `environments.delete` tombstones the environment and parks every resource in it; `environments.restore` brings all back. Windows: 7 days by default, 2–30 by plan setting; preview instances and `disposable` resources (H12 decision 17) have none. |
| 54 | **Purging early** is its own action: `resources.purge` / `environments.purge` with permission `resources:purge` (owners by default), a typed name, never for an agent or a deploy token, never while `prevent_destroy` is set. |
| 55 | **What it costs.** A parked resource has no workload time; storage time (volumes, buckets) continues until purge. The console shows "pending deletion, purged on {date}" in a Trash view per project. |
| 56 | **Purge** (program `resources.purge`, at the window's end): `environment.deleted` hooks (decision 47) → H01 decision 11's export rule → destroy → H01 decision 11a's archive. With `keep_last_backup` (default on for databases) the newest verified backup is kept 90 days and restorable to a new resource (H15). |

### 3.10 Image update policies

| # | Decision |
|---|---|
| 57 | **The policy** (resource spec `deploy.image_updates`, for image sources tracked by H08 decision 23): `{ mode: off \| notify \| apply, level: digest \| patch \| minor \| major, include[], exclude[] (tag globs), cooldown_hours: 24, window?: MaintenanceWindow, backup_first: true for data-bearing resources, on_failure: rollback \| rollback_and_restore }`. Without a policy H10's `deploy.auto` behaviour is unchanged. |
| 58 | **Flow.** `updates` consumes `source.image_updated`: a candidate outside `level`, `include` or `exclude`, or on the `skip[]` list, is ignored; otherwise an `upd_…` row is `pending`. `notify` raises `update.available` and waits for `updates.apply`; `apply` waits for the cooldown and the window (H02's gate), proves or takes a backup (H15), then calls `DeployRequests` with trigger `image_update`. |
| 59 | **Failure.** H10's health gate and automatic rollback decide. A failed update is `failed`, its digest is held so it is not retried, and `update.failed` is sent; `rollback_and_restore` also restores the pre-update backup (off by default). `updates.revert { update, restore_data }` does the same by hand later. |
| 60 | **Fleet run.** `updates.run { selector (labels), waves: 2 }` applies pending updates to matching resources in waves, the second only when the first is healthy; it is also the `nightly-update` flow's step. `updates.skip { version }` and `updates.hold { until }` per resource. |

### 3.11 Limits, events, audit

| # | Decision |
|---|---|
| 61 | **Limits** (`Quotas`; Hobby / Pro / Enterprise): child environments per project 2 / 10 / 100; flows per project 3 / 20 / 200; concurrent flow runs 1 / 5 / 50; a run lasts ≤ 7 days and a wait ≤ 72 h; lifecycle hooks per project 5 / 50 / 500; debug instances per environment 1 / 3 / 10; freezes 2 / 20 / 200. No new meter: copies, flow steps, hook runs and debug instances are the workload, storage and runner time they use. |
| 62 | **Events (H17) and audit:** `envsync.sync_started\|completed\|failed\|sanitizer_failed`, `environment.merged\|restored\|purged`, `flow.run_started\|waiting_approval\|failed\|succeeded`, `deploy.waiting_checks\|checks_failed\|frozen\|freeze_overridden`, `lifecycle.hook_failed\|cleanup_failed`, `debug.instance_created`, `update.available\|applied\|failed`, `resource.parked\|restored\|purged`. Every sync, override, purge, forced cleanup, debug instance and flow edit writes an audit row. |

### 3.12 Surfaces (constitution IX)

63. **Actions:** `environments.create|update` (grown), `environments.restore|purge`, `resources.purge`;
    `envsync.plan|sync|cancel|merge_up|lineage`, `envsync.runs.list|get`, `envsync.settings.get|set`;
    `previews.hooks.create|list|revoke`, `previews.pin|extend_cap|sync` and H12's settings actions with the new keys;
    `flows.list|get|create|update|delete|validate|bind|unbind|templates`, `flows.runs.plan|start|list|get|cancel|
    retry|approve|reject`, `flows.hooks.create|list|revoke`; `gates.get|set|explain|override`,
    `gates.freezes.list|create|update|delete`, `gates.checks.report`; `lifecycle.hooks.list|get|create|update|delete|
    run`, `lifecycle.runs.list`; `debugbox.create|list|get|extend|delete`; `updates.list|get|apply|skip|hold|revert|
    run`. **REST** under `/v1/envsync`, `/v1/flows`, `/v1/gates`, `/v1/lifecycle`, `/v1/debugbox`, `/v1/updates` and
    the grown `/v1/resources`, `/v1/previews`; hook URLs on the root router (the webhook exception). **CLI:**
    `ever-one env create|sync|merge|lineage|restore|purge`, `previews …`, `flows list|show|apply|bind|run|runs|retry|
    approve`, `gates explain|freeze|override`, `lifecycle …`, `debug <resource>`, `updates …`, `trash list`. **MCP**
    tools for each (`destructiveHint` on data sync, purge, override). **Permissions:** `envsync:read|run|manage`,
    `flows:read|write|run|approve|manage`, `gates:read|write|manage`, `lifecycle:read|write|run`,
    `debugbox:read|exec|manage`, `updates:read|deploy|write`, `resources:purge`. H52 classes: data sync and purge
    `data`; freezes and gate settings `rules`; debug `exec`. **Topics** `envsync:`, `flows:`, `gates:`, `updates:<workspace>`.
64. **Console:** the environment page gains parent, lineage, "Sync from parent" and the plan dialog (`envsync`); the
    Previews settings gain the new keys with a preview of the resulting name and host; Flows (editor as a form over
    the document, graph, run view, templates: `flows`); a Gates card per environment and the "why is it waiting"
    panel on a deployment (`gates`); Hooks with their outputs (`lifecycle`); "Debug" on a resource (`debugbox`);
    Updates tab and Trash view. Each page shows the equivalent command and is live on its topic.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/envsync` | T1 | new: slot `DataCopies`, `DataCopier`, `Staged`, `Sanitizer`, `Lineage`; `copier-fake` |
| `crates/contracts/flows` | T1 | new: slot `StepKinds`, `StepKind`, `FlowDoc`, graph validation, the expression subset; `step-fake` |
| `crates/contracts/deploy` | T1 | slots `DeployHolds`, `DeployRouting`, `DeployHooks`; `RunRequest.hold`, `RunRequest.output_file`, `RunStatus.outputs`; status `waiting_checks`; `DeployOptions.skip_release_commands[]` |
| `crates/contracts/vcs` | T1 | `commit_checks`, `pull_request_for_commit` (default `Unsupported`); the four providers and `vcs-fake` |
| `crates/contracts/resources` | T1 | `KindRegistration.park` / `unpark` (default: stop and start); environment fields `parent_id`, `branch`, `expires_at` |
| `crates/plugins/{envsync,flows,gates,lifecycle,debugbox,updates}` | T4 | new plugins (decision 1) |
| `crates/plugins/previews` (H12) | T4 | decisions 17–26: triggers, naming, schedule, teardown, stacks, groups across repositories, placement rules, caps, focus |
| `crates/plugins/resources` (H01) | T4 | park and restore, environment tombstones, purge program, Trash listing |
| `crates/plugins/deployments` (H10) | T4 | `admit` asks `DeployHolds`; triggers ask `DeployRouting`; hook steps; image updates defer to a policy |
| `crates/plugins/{databases,volumes,backups,objects}` and H44's store plugins | T4 | `DataCopier` implementations; `park` / `unpark` |
| `crates/runner-agent`, `crates/k8s-render` | T2 | the hold binary and mount; the output file read back with the run's end event |
| `packages/plugins/{envsync,flows,gates,lifecycle,debugbox,updates}`, `previews`, `resources` | — | decision 64 |

## 5. Surfaces

See decisions 63 and 64. A data sync, a purge and a freeze override each end in a typed confirmation.

## 6. Acceptance criteria

- **A-H49-1** Additive: with the six plugins off, boot is green and every H10, H12 and H01 test passes; with no
  `DeployHolds`, `DeployRouting` or `DeployHooks` provider the pipeline behaves as before (golden phase traces).
- **A-H49-2** A child environment gets every parent resource, plain variables and references, and no secret value (a
  planted secret is absent; control: `inherit_secrets` by an authorised owner copies it); its jobs are suspended.
- **A-H49-3** Each data mode creates the expected objects on the copier fake and on PostgreSQL in `node-sandbox`
  (`empty`, `backup`, `fork`); a staged copy is unreachable until released (connection refused; control: after release).
- **A-H49-4** Sanitisers run before release, in order; a failing script or assertion destroys the staged copy; planted
  personal rows are absent in the child (control: an unprotected parent without a sanitiser shows them).
- **A-H49-5** A protected parent is refused without the setting, and without a sanitiser on every copied resource;
  `shared` from it is always refused; limits refuse by name; one sync per source runs at a time.
- **A-H49-6** Sync down: the config diff is a change set and applies only by a person; a data sync replaces the
  child's data with an undo backup, and a crash at every step leaves either the old or the new data, never neither.
- **A-H49-7** A branch environment follows pushes to its branch; merging promotes without a build when the trees are
  equal and builds otherwise (builder fake counts).
- **A-H49-8** Preview triggers: label, comment command (ignored from a read-only account), tag, checks, schedule and
  webhook each create or update exactly one preview; two triggers with one name share it; a title marker prevents it.
- **A-H49-9** The preview schedule writes H38's object and pauses at the hour; teardown grace keeps the URL, then
  destroys; a stacked preview resolves against the lower one and returns to the template when it merges; a
  cross-repository group builds the matching branches; the per-preview cap pauses it.
- **A-H49-10** Untrusted previews in every new trigger get no secret and no copied data, and the withheld names are
  listed (control: a trusted one gets them). Lineage names source, point and sanitiser hashes and holds no data row.
- **A-H49-11** Flows: validation refuses cycles, unknown kinds and missing permissions; a run follows the graph with
  ≤ 5 in parallel; a worker kill at every step resumes exactly once; a flow whose editor lost access is paused.
- **A-H49-12** Each step kind of decision 28 passes its scenario on fakes (`wait` × 3; `webhook` with callback);
  `migrate` runs once; retry from a step reuses earlier outputs.
- **A-H49-13** A bound flow replaces the push trigger (no pipeline starts by itself; control: unbound); `enforce`
  refuses a direct deploy and still allows rollback; approvals are copied only when they satisfy H23's rule.
- **A-H49-14** Checks gate: the matrix of mode × check state × timeout gives the specified status on all four hosts'
  fixtures; One's own statuses are ignored; a newer commit supersedes a waiting one.
- **A-H49-15** A freeze holds or skips automatic deployments, never rollback; an override needs the permission and
  is audited; an external check blocks until reported; `gates.explain` lists every gate with its state.
- **A-H49-16** Lifecycle: each event fires at its point (phase trace); declared outputs become variables, undeclared
  ones are ignored, a sensitive one is a secret and in no log; a failing `environment.deleted` hook blocks the purge.
- **A-H49-17** A debug instance has the release's digest and configuration, receives no request under load (control:
  a replica does), is gone at its time-to-live and is refused on a protected environment without the rule.
- **A-H49-18** Delete parks: data, backups and hosts survive and restore returns the same id and URL; an agent and a
  deploy token cannot purge; purge runs hooks, export and archive in order; an environment restore returns everything.
- **A-H49-19** Image updates: filters, cooldown, window and backup-first hold as specified on `registry-fake`; a
  failing update rolls back, is held and not retried; a fleet run stops after an unhealthy first wave.
- **A-H49-20** Every action answers on REST, CLI and MCP; every section round-trips through H48's project file.

## 8. Not in this spec

Copies, forks, backups and volume clones themselves (H14, H15, H29, H13, H34, H44); the rollout, release commands and
promote (H10); approval rules (H23); the schedule object and pausing (H38); traffic splits (H40); protection, trust
rules, comments and statuses of previews (H41, H12); change sets and the project file (H52, H48); metrics (H16);
comments on previews (H57); a paused start of a crash-looping resource and a development container swap (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H49-1 | Production data in a child | Only with an owner's setting and a sanitiser on every copied resource; `shared` never. |
| Q-H49-2 | Secrets in a child environment | They do not follow it; names only. An owner may opt in, never silently. |
| Q-H49-3 | Merge of a branch environment | Promote without a rebuild when the trees are equal, else build; config goes up as a change set. |
| Q-H49-4 | A custom flow and H10's pipeline | The flow replaces the trigger; every deploy step still runs H10's pipeline. |
| Q-H49-5 | Whose rights a flow runs with | Its own, bounded by what its last editor held; paused when that person loses access. |
| Q-H49-6 | Restore window and billing of parked data | 7 days (2–30 by plan); storage time continues, workload time stops. |
| Q-H49-7 | Failed checks on a push | The deployment is skipped (`block` is opt-in); the timeout is 120 minutes. |
| Q-H49-8 | A cleanup hook that fails on delete | Environments wait for a person; previews proceed after three attempts. |
| Q-H49-9 | Debug instances on production | Refused unless an H23 rule allows it; volumes read-only. |
| Q-H49-10 | Default image update mode | `off` (H10's behaviour); catalog services may set `notify` in their templates (H22). |
| Q-H49-11 | Workspace-scoped flows over many projects | Allowed for `updates.run`, `backup` and `notify` steps in v1; other kinds stay project-scoped. |
| Q-H49-12 | Number of plugins | Six: each can be switched off alone, and none depends on another. |

## 10. Constitution check

I (six plugins; `DataCopies`, `StepKinds`, `DeployHolds`, `DeployRouting`, `DeployHooks` are slots with fakes; no
sibling edges) ✓ · II (no new third-party dependency) ✓ · III (lineage stores addresses and hashes, never rows; data
stays on the environment's capacity; nothing is deleted without a window and an export) ✓ · IV (every state change
through the outbox) ✓ · V (gate evaluation ≤ 5 ms without a provider call; a 50-step graph schedules in ≤ 10 ms) ✓ ·
VI ✓ · VII (a control for every refusal; crash injection in sync, flows and purge) ✓ · VIII (Postgres only; with
the plugins off H10 and H12 behave as before) ✓ · IX (decisions 63–64) ✓ · X (Zero's `environments.branches` read,
not replaced) ✓ · XII ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | What is added (additive, with defaults) |
|---|---|
| H01 | environment fields `parent_id`, `branch`, `expires_at`; `environments.restore\|purge`, `resources.purge`, permission `resources:purge`; `KindRegistration.park` / `unpark`; the tombstone parks instead of destroying; variable flag `inherit` belongs to H09 |
| H10 | `admit` asks `DeployHolds`; status `waiting_checks`; triggers ask `DeployRouting`; `pre_deploy`, `post_deploy` and `on_fail` call `DeployHooks`; `DeployOptions.skip_release_commands[]`; trigger `image_update` defers to a policy when one exists; `artefacts` waits on external checks |
| H12 | settings keys of decisions 17–25; preview hooks; groups across repositories; `preview.created\|destroying` events; database modes call `DataCopies`; the withheld-variable list |
| H08 | `commit_checks`, `pull_request_for_commit`; event `source.checks_changed`; `/ever preview <verb>` comment verbs; rebinding a resource's branch for a branch environment |
| H09 | variable origin `lifecycle:<hook>` (read-only), flags `inherit` (default true) and the child-environment copy rule |
| H13, H14, H15, H29, H34, H44 | a `DataCopier` each (quarantined staging, `release`, `replace`); `park` / `unpark`; H15 keeps the last backup of a purged resource 90 days and its retention ignores a parked one |
| H19, H04, H05, H07 | `RunRequest.hold`, the output file and `RunStatus.outputs`; the hold binary on nodes and clusters |
| H18 | attach to a debug instance (`exec` and `debug` kinds accept a `dbx_` subject) |
| H23 | `ActionApprovals` actions `flows.approve`, `debugbox.create`, `gates.override`, `envsync.sync`; approvals of a flow step may satisfy an environment rule |
| H38 | `previews.schedule` writes the `preview` environment's schedule; a hold `data_sync` on a child's dependents |
| H16, H17, H40 | step conditions read `MetricQuery` and uptime states; decision 62's events; `traffic.*` callable from a step |
| H22, H24, H25 | templates may set `deploy.image_updates`; decision 61's quotas and the `preview:<ref>` cap; Trash view, lineage chip, the gate panel on deployments |
| H48, H52 | sections `envsync`, `previews`, `flows`, `gates`, `lifecycle`, `updates`; cloned environments for agent runs use `environments.create { parent, data, ttl_hours }` |
