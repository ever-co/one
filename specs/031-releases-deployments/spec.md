# Spec H10: Releases and deployments — triggers, queue, release commands, health-gated rollout, rollback, promote

**Parents:** [H01](../022-resource-model/spec.md) (releases, decision 8: one resource per environment linked by name),
[H02](../023-durable-programs/spec.md) (programs, exclusivity, `NeedsHuman`), [H03](../024-compute-targets/spec.md)
(decision 12: `deployments.rollout` "on failure, H10's automatic rollback policy"), [H05](../026-node-runtime/spec.md)
(rolling and recreate strategies, rollout timeout), [H08](../029-sources/spec.md) (`source.changed`,
`source.image_updated`), [H09](../030-config-secrets/spec.md) (resolved configuration, drift policy).

---

## 1. What this adds

H03 can roll one release onto a target. H10 turns that into deployments people run every day: what starts one, how
concurrent ones queue, migrations before the switch, a health gate after it, automatic and manual rollback, promotion
without a rebuild, and a history that explains every change.

| Piece | Where |
|---|---|
| **The pipeline program** `deployments.pipeline`: admit → source → build (H11) → release (H01) → artefact check → approval → pre-deploy commands → rollout (H03) → verify → post-deploy commands → finish | `crates/plugins/deployments` (exists, extended) |
| **Triggers**: push, tag, manual, API, deploy hook URL, image update, configuration change, promote, rollback, restart | `deployments` consumers + `/v1/hooks/deploy/{hook}` |
| **Queue and concurrency policy** per resource; deploy windows per environment | `deployments` |
| **Release commands** (pre/post deploy, first deploy only) run in the new release's image and configuration | child program `deployments.release_command` |
| **Rollout policy and verification window** (H05/H07 execute the strategy) with smoke checks and **automatic rollback** | resource spec block `deploy` (schema in `crates/contracts/resources`) |
| **Manual rollback** and **promote between environments** without rebuild | `deployments` actions |
| **History and diff** of deployments and releases | `p_deployments` columns, `/v1/deployments/releases/{a}/diff` |
| **Hooks other specs plug into**: `DeployApprovals` (H23 fills), `DeployRequests` (H09, H12, H20, H21 call) | `crates/contracts/deploy` |

## 2. User scenarios

1. **Push to deploy with a migration (P1).** A push to `main` changes `api`. The pipeline builds (H11), creates release
   `rel_7`, runs the pre-deploy command `api migrate` with the database owner role, rolls out two replicas, watches the
   60-second verification window, and reports `ready`. *Test:* fake target + fake builder; step effects counted once
   under crash injection at every step (H02 harness).
2. **A bad release rolls itself back (P1).** `rel_8` passes readiness but crash-loops 20 seconds after the switch. The
   verification window fails, the pipeline rolls `rel_7` back out without a build, and the deployment reads
   `rolled_back` with the crash evidence. *Test:* `workload-fake` fault profile "fail after switch"; zero builds.
3. **A failed migration changes nothing (P1).** `rel_9`'s migration exits 1: no replica is touched, the deployment
   reads `error` with reason `release_command_failed: migrate` and the command's log tail. *Test:* fake target
   asserts no apply happened.
4. **One-click rollback (P1).** From the history a member rolls `web` back to `rel_5`; its images and pinned
   configuration come back (H09 decision 20), no build runs. *Test:* digest equality; secret versions pinned.
5. **Promote staging to production (P1).** `promote web --from staging --to production` reuses staging's image
   digests with production's variables, placement and sizing. *Test:* production release digests equal staging's;
   production config hash differs; zero builds.
6. **A CI-built image (P1).** A workflow pushes `ghcr.io/acme/web@sha256:…` and calls the resource's deploy hook with
   `image=<digest>`. *Test:* hook → pipeline without a build; a digest from another repository is refused.
7. **Five pushes in a minute (P1).** Only the newest commit is built; older queued deployments end `superseded`; a
   rollout in progress is never interrupted. *Test:* random arrival property test.
8. **Protected production (P2).** With an approval rule (H23), a production deployment waits in `waiting_approval`;
   a second admin approves and it proceeds. *Test:* slot fake requiring two approvals; self-approval refused.
9. **Deploy windows (P2).** `production` accepts automatic deploys Monday–Thursday 09:00–16:00 Europe/Berlin; a push
   on Friday waits until Monday. *Test:* fake clock.

## 3. Decisions

### 3.1 The pipeline

1. **`deployments.pipeline`** (H02 program, owner `deployments`, subject the resource): labels `admit` (billing gate
   `DeployGates`, deploy window, queue policy) → `source` (commit, upload or digest; H08 `SourceResolver` for "latest")
   → `build` (child `builds.run`, H11; skipped for image sources, for a reused fingerprint, or ending the pipeline
   `skipped` when H11 finds no watched change) → `release` (H01 `Releases` slot with H09's resolved configuration) →
   `artefacts` (H11 signature verification when the environment requires it, then every check registered in H30's
   `ArtefactChecks` slot: `Pass` and `Warn` continue, `Warn` findings recorded in `notes`; `Block` ends the pipeline
   `error` naming the findings; `Pending` waits, bounded by the pipeline deadline) → `approve` (decision 22) →
   `pre_deploy` → `rollout` (child `deployments.rollout`, H03, started as approved, so its own approval step is a no-op)
   → `verify` → `post_deploy` → `finish` (pointer, events). `on_fail` → decision 15; `on_cancel` → decision 25.
2. **One pipeline at a time per resource** (exclusivity group `resource-deploy`, mode `Queue`). Rollouts are never
   interrupted by a newer deployment: the newer one waits for the running rollout to finish, because a half-switched
   set of replicas is worse than a 1–2 minute wait. H10 owns this rule and the rollout strategy object (decision 15);
   H03 decision 12's exclusivity is `Queue` for a newer release, and `Supersede` applies only when the user cancels
   the running one (decision 25) or for generation bumps that do not come through a pipeline (placement changes, H03
   decision 11).
3. **One deployment row per pipeline** in `p_deployments.deployments` (H03 adds `release_id`, `target`; H10 adds
   `resource_id`, `trigger`, `trigger_detail`, `parent_id`, `build_id`, `program_id`, `phases`, `reason`, `notes`).
   Workload deployments use the existing statuses plus `waiting_approval`, `releasing`, `deploying`, `verifying`,
   `rolled_back`, `superseded`, `skipped`; terminal ones (`ready`, `error`, `canceled`, `rolled_back`, `superseded`,
   `skipped`) stay sticky (the existing rule). Zero deployments keep their subset and code path.
4. **The pointer** per resource: `p_deployments.release_pointers (resource_id PK, release_id, deployment_id,
   previous_release_id, rolled_back, updated_at)`, written by the `finish` step (and by H03's `switch` for
   pipeline-less rollouts) in the same transaction as the deployment's terminal status.

### 3.2 Triggers

5. **Automatic triggers**, each a durable consumer: `source.changed` (push or tag, H08) and `source.image_updated` when
   the resource's `deploy.auto` is on (default on for every binding: binding a branch means "deploy it");
   `config.drifted` when the resource's policy is `redeploy` or `restart` (H09 decision 23). Each records
   `trigger_detail` (commit, message head ≤ 120 characters, author, ref, or digest).
6. **Manual and API:** `deployments.deploy { resource, commit? | ref? | image? | upload?, force_rebuild, no_cache,
   outside_window, note }`. For an upload, supply both `upload_id` and `expected_generation`. They must match
   the current resource. This pair selects one idempotent pipeline. A resource deploy without a selector pins
   the current upload automatically if one is attached. H11 checks it before building and the release compiler
   requires the same generation. The Zero form (`project`, `env`) keeps working unchanged. **Group deploy:**
   `deployments.deploy_environment { environment, resources? }` deploys every resource with a new commit or drift,
   ordered by `depends_on` (a dependent waits until its dependency's pipeline ends `ready`). When no resource of the
   group declares `depends_on`, the order is derived from the `refs` between them: a resource
   waits for every resource of the group whose output its `refs` name, also through resources outside the group.
   A cycle of references is deployed in parallel, after what any of its resources references outside it, and the
   answer lists it (`cycles`, with `ordered_by` saying which order was used).
7. **Deploy hooks** (for CI and other tools): `p_deployments.hooks (id dhk_…, workspace_id, project_id, label,
   token_hash, secret_sealed, selector { resource_ids[] | environment_id }, allowed_params, created_by, last_used_at,
   revoked_at)`. URL `POST /v1/hooks/deploy/{hook id}`; **no secret ever travels in the URL**: the caller sends either
   `Authorization: Bearer odh_…` (a 256-bit token shown once, stored as SHA-256, the core credential rule) or
   `X-Ever-Timestamp` + `X-Ever-Signature-256: sha256=<HMAC(secret, timestamp + "." + body)>` (replay window ±5
   minutes). Parameters (JSON body) `ref`, `commit`, `image` (a digest or tag that must belong to the resource's own
   image repository), `preview_ref` (H12), `cancel_previous` (`none` | `queued` | `building`); answers `202` with
   deployment ids. 30 calls per minute per hook; 10 failed authentications per minute from one address → `429` for 15
   minutes. Only `POST`. Rotating a hook revokes the old token and secret at once.
8. **Lifecycle actions** without a new release: `resources.restart` (rolling restart of the current release; a
   deployment row with trigger `restart`), `resources.stop` (every process to 0 replicas, release and routes kept),
   `resources.start`. "Deploy" always means: resolve the source → reuse or build → new release → roll out; there is
   no hidden rebuild behind "restart".

### 3.3 Queue, concurrency, windows

9. **Queue policy** per resource `deploy.queue: supersede (default) | all`, defaulting from the environment's
   setting (previews always `supersede`). With `supersede`, a new pipeline ends every
   older pipeline of the resource that has not reached `approve` (status `superseded`); an older one in `build` is
   cancelled too when `deploy.cancel_building` is true (default true; false on protected environments). Pipelines
   past `approve` are never superseded. With `all`, up to 20 queue; the 21st is refused (`429`).
10. **Concurrency:** resources deploy independently; preview refs (H12) never wait for production. Builds are limited
    by H11, applies by targets (H03). A group deploy runs at most 5 pipelines of one environment at once (setting).
11. **Deploy windows** per environment: `deploy_windows: [MaintenanceWindow]` (H01 decision 28's type, so every
    window in One has one shape; the console shows them in the viewer's time zone). Automatic triggers outside a
    window wait in `admit` through H02's window gate (decision 9a; status `queued`, reason "window opens at …");
    manual deploys outside a window need
    `outside_window: true` and are audited; rollbacks, restarts and stops are never held.

### 3.4 Release commands

12. **Definition** (resource spec `deploy.release_commands[]`): `{ name, phase: pre|post, when: every|first, process
    (whose image and configuration it uses; default the first process), command[], env { NAME: H09 expression },
    timeout_seconds (600, ≤ 3600), on_failure: fail|continue (post only) }`. Typical: `pre` `migrate` with
    `DATABASE_URL: ${{ db.owner_url }}` (the database's owner role, H14; Ever Ops'
    `ever-ops migrate`). `first` runs only when the resource has no earlier `ready` deployment (first-deploy setup).
13. **Execution:** child program `deployments.release_command` applies a one-shot process (`restart: never`, name
    `release-<deployment>-<name>`) of the **new** release on the resource's target through `WorkloadTarget::apply`,
    polls `observe` until it exits, streams its logs (H16 `system` records tagged `release_command`), and destroys
    it. No change to the H03 trait; Kubernetes maps it to a Job (H07). Pre-deploy commands run while the old release
    serves, so migrations must be backward compatible (documented; schema rollback is the app's concern).
14. **Failure:** a failing `pre` command ends the pipeline `error` (`release_command_failed: <name>`) before any
    replica changes; a failing `post` command with `fail` triggers decision 15, with `continue` it is recorded in
    `notes`. A timeout kills the process (SIGTERM, then SIGKILL after 10 s).

### 3.5 Rollout policy and verification

15. **Policy** (resource spec `deploy.rollout`): `strategy` (`rolling` default, `recreate`; per-process override and
    `singleton` as H05 decision 14), `max_surge` (1), `max_unavailable` (0), `min_ready_seconds` (0),
    `timeout_seconds` (600, ≤ 3600; H03 Q-H03-2), `verify_seconds` (60, 0–1800), `smoke[]` (≤ 5), `auto_rollback`
    (true), `gate` (none; a process that rolls out first, the others once it is ready on the
    release, and the rollout fails with it). H05 (nodes) and H07 (Kubernetes) execute the strategy; H10 chooses it
    and judges the result.
16. **Verification window** after the switch: every 2 s the pipeline reads `observe`; it fails when a process enters
    `CrashLoop`, restarts more than twice, or has fewer ready replicas than desired for more than 15 s in a row.
    **Smoke checks** `{ path, route | port, expect_status (200), expect_body (substring, optional), via: internal |
    public, timeout_seconds (10) }` run at the start and every 15 s; each must pass at least once and never fail twice
    in a row. Internal checks run on the node (an additive `probe.http` command in H04's protocol); public checks run
    from the control plane through `outbound::public` against the resource's URL.
17. **Automatic rollback:** a failed rollout (timeout or never ready) needs none, because the old replicas never
    stopped (H05 decision 16): the deployment ends `error` with "previous release kept serving". A failed verification
    or a failing `post` command with `fail` starts a rollout of the previous release (no build, no release commands),
    recorded as a child deployment (`trigger: auto-rollback`, `parent_id`); the original ends `rolled_back`, with a
    note when a pre-deploy command ran ("migration not reverted"). Auto rollback never triggers another one; if it
    fails, the program waits as `NeedsHuman` (H02 decision 8) and emits `deployment.rollback_failed`.

### 3.6 Rollback and promote

18. **Manual rollback** `deployments.rollback { resource, to (default the previous serving release), keep_config
    (false), run_release_commands (false) }` points the resource at an existing release (H01 scenario 3): same digests,
    same pinned configuration (H09 decision 20, with a note when a secret version has expired). `keep_config: true`
    creates a new release from the old digests and the current configuration. Any release kept by H01 retention (50
    per resource + pointed) can be the target; H11 retention keeps its images. Rollback, restart and stop pass the
    billing gate always (the re-point rule, R152).
19. **Promote** `deployments.promote { resource, to_environment, release (default the source's current) }` creates a
    release of the **same-named** resource in the target environment (H01 decision 8) from the source release's
    digests and the target's own configuration, placement and sizing, then runs the pipeline from `release` (approvals
    and release commands of the target apply). Refused when the target resource is missing (the console offers to
    create it), when the target environment's `allowed_sources` excludes the source environment, and on `gitops`
    targets: Ever's own fleet apps promote by the branch cascade (fleet rules: one environment's image never on
    another's domain; cascade only).

### 3.7 History and diff

20. **History:** every deployment row with trigger, actor, commit, release, build, phases with timings, reason and
    approvals; kept 365 days and at least the last 100 per resource (Zero rows keep their own rules). `deployments.list`
    filters by resource, environment, status, trigger, actor.
21. **Diff** `GET /v1/deployments/releases/{a}/diff?to={b}`: images per process, variables (added, removed, changed;
    plain values shown, secrets as "changed" with version numbers only), files, ports, routes, resources, replicas,
    probes, commands, and the source range (commits ≤ 50 with message heads and authors through H08, plus the host's
    compare URL). The console shows it before a promote or rollback and on every deployment.

### 3.8 Approvals and gates

22. **`DeployApprovals`** (slot in `crates/contracts/deploy`): `requirement(ApprovalQuery { workspace, project,
    environment, resource, trigger, actor }) → { approvals: u8, eligible: selector, timeout }`. With no provider (H23
    absent) nothing needs approval. The pipeline waits on semaphores `approve` / `reject`; decisions are rows in
    `p_deployments.approvals (deployment_id, account_id, decision, comment, at)`; distinct approvers only, never the
    requester; timeout (default 72 h) ends `canceled`. Permission `deployments:approve` (new). H23 sets "two approvals
    on production".
22a. **H23's additive answer fields are honoured** by the `approve` step: `deny` (a problem) ends the pipeline
    `rejected` with that problem before any approver is asked (only H23's `admin` override lifts it);
    `recent_auth_minutes` makes `deployments.approve` refuse a decision from a session not signed in or re-proved
    within that many minutes (`reauth_required`; a fresh session passes); `wait_minutes` holds the pipeline in
    `waiting_approval` (reason "wait timer, ends …") for that long after the last required approval. Rollbacks ask
    with `trigger: rollback`, so H23's `rollback_without_approval` applies. `deployments.approve|reject` use H23's
    validator, one rule for both kinds of approval.
22b. **`ActionApprovals`** (H23's slot in `crates/contracts/deploy`): every H10 action that does not run a pipeline
    (`resources.restart|stop|start`, `deployments.hooks_create|hooks_revoke`) asks it with its action name before
    acting: `Allow` acts, `Deny` refuses with the problem, `Pending` answers `202` with the request id and the action
    runs when the request is approved (H02 `wake`). With no provider, or no rule naming the action, the answer is
    `Allow`.
23. **`DeployRequests`** (slot in `crates/contracts/deploy`): `request(DeployRequest { resource, trigger, source:
    head | commit | image | upload | release, actor, options }) → DeploymentId`, the single entry other plugins use
    (H09 drift, H12 previews, H20 tenant waves, H21 Zero sites); no plugin starts pipelines another way.

### 3.9 Cancel, events, surfaces

24. **Events** (topic `deployments:<workspace>`, exists): `deployment.queued|started|waiting_approval|approved|
    rejected|succeeded|failed|rolled_back|rollback_failed|canceled|superseded|skipped`, allow-listed fields `id,
    resource_id, project_id, environment_id, release_id, status, trigger, phase, commit_short, at`. H17 sends
    notifications from them.
25. **Cancel** (`POST /v1/deployments/{id}/cancel`, exists): before `rollout` it ends the pipeline (cancelling the
    build, stopping a running release command with a warning); during `rollout` or `verify` it rolls back to the
    previous release as decision 17 and ends `canceled`.
26. **Surfaces:** actions `deployments.deploy|deploy_environment|rollback|promote|cancel|approve|reject|list|get|diff`,
    `deployments.hooks_create|hooks_list|hooks_revoke`, `resources.restart|stop|start`. REST (plugin prefix
    `/v1/deployments`): `POST|GET /v1/deployments/resources/{id}`, `POST
    /v1/deployments/resources/{id}/{rollback|promote|restart|stop|start}`, `POST
    /v1/deployments/environments/{e}/deploy`, `POST /v1/deployments/{id}/{cancel|approve|reject}`, `GET
    /v1/deployments/releases/{a}/diff`, `GET|POST /v1/deployments/deploy-hooks?project={p}`, `DELETE
    /v1/deployments/deploy-hooks/{id}`; the hook URL `POST /v1/hooks/deploy/{hook}` is mounted on the root router (the
    platform's webhook exception, like `/v1/hooks/github`). CLI `ever-one deploy <resource> [--commit|--ref|--image]
    [--force-rebuild] [--no-cache] [--wait] [--follow]`, `ever-one rollback|promote|restart|stop|start`, `ever-one
    deployments list|get|logs|cancel|approve|reject`, `ever-one releases diff`, `ever-one hooks create|list|revoke`. MCP
    tools for each. **Permissions** (H23's verbs): `deployments:read`, `deployments:deploy` (deploy, rollback, promote,
    restart, stop, start, cancel; `deployments:create` and `deployments:write` imply it), `deployments:approve`
    (decision 22), `deployments:manage` (deploy hooks).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/deploy` | T1 | `DeployApprovals`, `DeployRequests` slots; `DeployTrigger`, `DeployRequest`, `ApprovalQuery` types |
| `crates/contracts/resources` | T1 | `schema/deploy.schema.json` (decisions 5, 9, 12, 15) for the `app`, `static`, `stack` kinds; `Releases` slot use |
| `crates/contracts/node-proto` | T1 | `probe.http` command (additive, H04 decision 13's rule for unknown commands) |
| `crates/plugins/deployments` | T4 | pipeline and release-command programs, consumers, hooks, pointers, history columns, diff, approvals, actions |
| `packages/plugins/deployments` | — | deployment page (phase timeline via `ProgramTimeline`, logs, approvals), history with filters, diff view, rollback and promote dialogs, hooks page |

## 5. Surfaces

See decision 26. The resource header gains Deploy, Restart, Rollback and Promote buttons; the deployment page shows
the pipeline's phases live (H02 timeline), the build log (H11), release-command logs, the verification result and the
diff against the previous release.

## 6. Acceptance criteria

- **A-H10-1** Every existing deployments, hosting and Zero e2e test passes unchanged (Zero deploy, promote, rollback,
  per-ref previews, the race tests of spec 003 decision 18).
- **A-H10-2** Crash at every pipeline step: each effect (build start, release row, command run, apply) happens once
  and the pipeline ends in the right state (H02 harness).
- **A-H10-3** A failing pre-deploy command leaves the target untouched (fake counts zero applies) and the deployment
  carries the command's log tail.
- **A-H10-4** A release failing in the verification window is rolled back automatically without a build; a failed
  auto rollback waits as `NeedsHuman` and never starts a second rollback.
- **A-H10-5** Manual rollback restores digests and pinned configuration with zero builds; `keep_config` produces a new
  release with the old digests and the current `config_hash`.
- **A-H10-6** Promote copies digests, applies the target's configuration, is refused for a missing target resource,
  for a disallowed source environment and on a `gitops` target (each with a passing control).
- **A-H10-7** Queue property test (random arrivals of pushes, manual deploys, rollbacks): the newest source wins,
  older queued pipelines end `superseded`, no rollout is ever interrupted, no two pipelines of a resource run at once.
- **A-H10-8** Deploy hooks: the token is stored hashed and shown once; a token placed in the URL or query is never
  accepted; a signature outside the replay window or over a changed body is refused (a fresh signature is the
  control); an image digest from another repository is refused; rate limits answer 429; a revoked hook answers 404 at
  once.
- **A-H10-9** Deploy windows hold automatic triggers under a fake clock; rollbacks pass; outside-window manual deploys
  are audited.
- **A-H10-10** Approvals: required count enforced, self-approval refused, timeout cancels, rejection ends the pipeline
  before any release command runs.
- **A-H10-11** The release diff lists every changed field and never a secret value (planted secret in both releases).
- **A-H10-12** Events carry only the allow-listed fields; every action is reachable from REST, CLI and MCP.
- **A-H10-13** A `source.changed` (push and tag) or `source.image_updated` for a resource with `deploy.auto` on starts
  exactly one pipeline with `trigger_detail` filled; with `deploy.auto` off it starts none (the same event with auto on
  is the control); a redelivered event starts no second pipeline.
- **A-H10-14** `resources.restart` rolls the current release with zero builds and zero new releases; `stop` takes every
  process to 0 replicas and keeps release and routes; `start` brings them back; `deploy --force-rebuild` builds even
  for a reused fingerprint (a plain deploy reusing it as control).
- **A-H10-15** With slot fakes: a `deny` answer ends the pipeline `rejected` with no approver asked; an approval from a
  session older than `recent_auth_minutes` is refused (a fresh session as control); `wait_minutes` holds the pipeline
  under a fake clock; an `ActionApprovals` `Pending` holds `resources.stop` until approval (`Allow` as control); an
  `ArtefactChecks` `Block` ends the pipeline before `approve` and `Warn` continues with the findings in `notes`.

## 7. Not in this spec

Approval rules, protected-environment policies and deploy tokens (H23); preview environments (H12); scheduled and
one-off jobs beyond release commands (H19); canary traffic splits for one resource (later; tenant waves are H20);
building (H11); edge switching (H06/H05); Kubernetes execution (H07); notifications delivery (H17).

## 8. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H10-1 | Auto-deploy on push for production | On for every bound branch; production waits only if H23 rules or a deploy window say so. |
| Q-H10-2 | Verification window | 60 s, auto rollback on. |
| Q-H10-3 | Promotion to another environment's domain | Allowed for resources on node and Kubernetes targets (same image, the target's own configuration and domain); refused on `gitops` targets, where each environment runs the image built for it from its own branch. |
| Q-H10-4 | History retention | 365 days and at least 100 per resource. |
| Q-H10-5 | A running build when a newer push arrives | Canceled, except on protected environments. |
| Q-H10-6 | Approval timeout | 72 hours, then `canceled`. |
| Q-H10-7 | A running rollout when a newer release arrives (H03 decision 12 `Supersede`) | Not interrupted: the newer release queues behind it (decision 2; H03 decision 12 is `Queue`); `Supersede` only when the user cancels, and for pipeline-less generation bumps. |
| Q-H10-8 | Deploy hooks by resource label (fan-out) | Selectors by resource ids or environment; a label selector over H01's resource `labels` (H23 conditions use the same column) can be added as a field. |

## 9. Constitution check

I (an existing plugin extended; approvals and requests through contract slots; fakes for target and builder) ✓ ·
II (no new third-party dependency beyond `similar` (Apache-2.0) for text diffs) ✓ · III (releases and history
exportable; rollback needs no rebuild) ✓ · IV (every phase live through the outbox, allow-listed) ✓ · V (history lists
keyset-paginated on the seeded corpus) ✓ · VI ✓ · VII (crash injection, property tests, controls) ✓ · VIII ✓ · IX ✓ ·
X (Zero deploy behaviour unchanged) ✓ · XII ✓ · XIII (D-H0) ✓.
