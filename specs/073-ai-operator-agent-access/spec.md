# Spec H52: AI operator and agent access — a failure explains itself with the lines that prove it, and AI agents use One through a read-only-by-default door where every change is planned, approved by a person and audited

**Parents:** [H23](../044-access-control/spec.md), [H36](../057-programmability/spec.md),
[H16](../037-observability/spec.md), [H10](../031-releases-deployments/spec.md), [H02](../023-durable-programs/spec.md),
[H46](../067-inference-fleet/spec.md) and spec 017, H45; the H52 row of the [README](../hosting/README.md).

---

## 1. What this adds

Without H52 the assistant acts as its person, an outside agent is somebody's API key, and a failed deploy is a red
badge. H52 adds:

| Piece | Where |
|---|---|
| **Agent principals**, policies, budgets, the gate, the call log, definitions (kind `agent`), runs | new plugin `crates/plugins/agents`, schema `p_agents` |
| **Change sets**: ops with diffs, approval, apply as a program, undo | new plugin `crates/plugins/changesets`, schema `p_changesets` |
| **The AI operator**: investigations, the signature catalogue, findings, the evaluation corpus | new plugin `crates/plugins/operator`, schema `p_operator` |
| **Contracts** (policy and `decide`, the token codec, slot `ChangeSets`) and **the bounded model and tool loop** | new `crates/contracts/agents` (T1), `crates/agent-loop` (T2) |
| **One's own inference gateway as a model provider** (fleet models, the workspace's vendor key) | new plugin `crates/plugins/model-one` |
| **The seam in the action layer** (`Principal::Agent`, `Action::class`, `Action::plan`, `AgentGate`) and the **tool-server grant** | `crates/core`, `plugin-api`, `auth`, `tenancy`; plugin `mcp` |

## 2. User scenarios

1. **A failed deploy explains itself (P1).** `web` listens on 8080 while its port says 3000; the rollout fails
   its health gate. Within 60 s the deployment page shows the cause, the health-check event and the log line `listening on
   :8080` (linked), confidence high, and a proposed change "port 3000 → 8080". Nothing changes until Dana reviews the diff
   and approves. With no model configured the same diagnosis comes from rules and nothing leaves the server.
2. **An outside agent connects (P1).** A coding tool opens `/mcp`; Dana signs in, picks project `shop`, leaves "read-only"
   ticked. The tool reads logs and gets `403 agent_read_only` on a deploy.
3. **An agent proposes, a person approves (P1).** A workspace agent with preset `full` calls `resources__update` and
   `variables__set`; each answers `202` with an op and a diff; Lee approves the set; the apply program runs both; the audit
   names the agent, its owner, the set and Lee.
4. **A token narrowed offline (P1).** With the network off, `ever-one agents tokens attenuate --actions logs.query
   --resource res_… --ttl 15m` yields a token that reads that resource's logs for 15 minutes and nothing else.
5. **A fixer agent and the kill switch (P2).** "Fix with agent" runs `failing-deploy-fixer` in a clone of staging and ends
   with a pull request and a preview. "Stop all agents" refuses every agent token on the next request and cancels runs.

## 3. Decisions

### 3.1 Ownership

1. **Three plugins with no edge between them:** `agents` (ids `agt_` agent, `atk_` token, `apl_` policy version, `arn_` run,
   `afb_` feedback), `changesets` (`chg_`, `cho_` op), `operator` (`ivg_` investigation, `fnd_` finding), all
   `hosting_verbs`; plus the provider `model-one`.
2. **Words.** "The AI operator" is this product piece (other specs' "operators" are "the installation's administrators"
   here); an "agent" is an AI client of One's API. **The assistant (spec 002) stays the chat surface** and acts as the
   person: it gains decision 29's model source, the `operator.*` tools, and a confirm step showing a change set for a
   guarded action.

### 3.2 Agent principals and tokens

3. **An agent is an account of kind `agent`** (H23's `one_accounts.kind` gains the value): no email or session, base role
   `guest`, never a builder, an approver or a seat. It has a name, an **owner** (a person, required), a **purpose**
   (required; shown on every approval and audit view), an origin (`manual`, `grant`, `definition`, `system`) and an
   **expiry** (90 days by default, at most 365; none for `definition` and `system`).
4. **Two modes.** `delegated`: acts for its owner with the owner's effective rights (H23, per request) and nothing more; any
   member creates one for themselves (`agents:use`); tool-server grants create them. `workspace`: rights from its own H23
   bindings, like a service account; created with `agents:manage`, each binding still needing `access:manage`. An owner who
   leaves the workspace pauses the agent until an admin names another.
5. **A request passes only if every layer agrees; none can widen:** H36's `agent_allowed` → H23 rights → token caveats (7) →
   rate limits and budgets (17, 18) → policy (9–11) → class tier (12).
6. **Token format (settled): a signed, attenuable token** `onea_…`: an HMAC-SHA256 chain over its caveats, rooted in a key
   derived from the installation's sealing key and the token id (plan §2). **No token secret is stored.** H23's `one_` and
   `oned_` keys stay opaque; deriving from them on the server was rejected (nothing works offline).
7. **Caveats only narrow** (expiry, projects, environments, resources, actions down to one command, classes, read-only,
   source networks, audience, request and spend ceilings, a nonce: plan §2); an unknown type is refused. **Offline
   narrowing:** `ever-one agents tokens attenuate` uses no network; the SDKs export `attenuate()`. **Revocation** by token
   id (every derivation dies), by nonce (one derivation and its children), by agent and by the kill switch, checked on every
   request, uncached.
8. **Run tokens.** A run One hosts gets a token One attenuates itself (audience `run:<arn>`, the run's deadline, the
   definition's scope and tools). In a sandbox the code never holds it: H45's proxy substitutes it into calls to One's API.

### 3.3 Policy, evaluated per request

9. **Mechanism (settled): H23's condition language, grown; no policy engine.** A policy is an ordered list of at most 64
   rules `{ effect: allow | plan | deny, when, note }`; the first match wins; no match falls to the preset. One version is
   active per agent; a workspace **baseline** policy (`deny` and `plan` only) is evaluated first. `when` is H23 decision 6's
   clause list with new attributes (the action and its class, the source, time of day and week, budget left, ops already
   planned, the owner's presence) and operators `glob`, `lt`, `gte` (plan §2). A policy engine was rejected (Q-H52-2): a
   second syntax, and no compilation to H23's SQL list filters.
10. **Presets** (used when no rule matches, and by the tool server). `read-only` (default): reads allowed (logs, audit and
    terminal only when granted), every write denied. `deploy`: also class `deploy`, allowed outside protected environments
    and planned inside them. `full`: also other `open` writes and `guarded` classes, as `plan` approved by a person.
11. **Two enforcement points, one function.** (a) `invoke` calls slot `AgentGate` only for `Principal::Agent`: for a
    mutating action it first calls `Action::plan` (decision 14), which resolves scope and diff, then `decide`: `allow` runs
    it, `plan` appends an op, `deny` answers `403` naming the rule. (b) `authorize_scoped` and `visible` (H23) apply the
    token's scope caveats and the policy's scope conditions, so reads, lists, search, topics and tool discovery show only
    what the agent may reach. With no gate provider an agent is refused: it fails closed.
12. **Action classes and tiers.** `Action::class()` is a new default method derived from the permission verb (`read`;
    `deploy`, `run` → `deploy`; `create`, `write`, `attach`, `use` → `write`; `delete`; `exec`; `manage`, `install`,
    `approve` → `admin`); a plugin overrides it where needed. A boot check refuses a destructive action that resolves to
    `open`. An installation may move a class to `guarded`, never back.

    | Tier | Classes | Rule |
    |---|---|---|
    | `open` | `read`; `deploy`; `write` on apps, static sites, stacks, sites, functions, jobs, previews, sandboxes, non-secret variables, scaling | the preset and the policy decide |
    | `guarded` | `delete`; `data` (restore, purge, database, volume, bucket, backup policy); `secrets` (setting a value); `access` (bindings, roles, members, tokens, single sign-on, agents and policies); `exposure` (public database endpoints, TCP and UDP routes, removing protection or an allow-list); `infra` (servers, pools, clusters, networks, virtual machines); `exec` (terminal, exec, file writes, port forwards); `billing`; `protected-deploy`; `rules` (approval rules, edge security rules, freezes) | at most `plan`, and a person approves (decision 15); an `allow` rule is clamped |
    | `closed` | H36 decision 7's list (issuing credentials, disclosing secrets, break-glass), approving or overriding anything, `agents.kill` | never for an agent; not listed |

### 3.4 Change sets: plan → approve → apply

13. **Object.** A change set has an author, an origin (`agent`, `operator`, `assistant`, `person`), at most 50 ops, a plan
    hash and an expiry (72 h; at most 30 days); states `draft → proposed → approved → applying → applied | failed`, and
    `rejected`, `expired`, `void`. An op is `{ action, input, class, scope, diff, reversible }`. The set records each
    touched object's generation at plan time (`base`).
14. **Plan.** `Action::plan(cx, input) → Planned { scope, diff, base, reversible }` is a new default method (default: an
    opaque diff); an action that edits a stored spec returns before and after, and every mutating hosting action must return
    a real scope (boot check). Planning calls no target and writes only the change set. An agent's planned calls collect in
    one draft per session and answer `202 { change_set, op, diff }`; `changesets.propose` asks for approval. Effect `allow`
    makes a one-op set marked `auto`, applied in the same request, so **every agent mutation has a change set and a diff**.
15. **Approval.** An agent's change set needs at least one approval from a **person** who is not the author, holds every
    op's permission in its scope (H23) and, for a guarded op, has a session proved within 15 minutes. H23's
    `ActionApprovals` is asked too (`action: changesets.apply`), so an environment's rule (two approvals, a group, a freeze)
    applies on top. Agents and service accounts never approve. `changesets.approve` is not `agent_allowed`: console, or the
    CLI with a key from an interactive device grant plus the set's typed short code; never the tool server or the assistant.
16. **Apply** is program `changesets.apply` (H02; one per environment at a time): `recheck` (every base generation
    unchanged, else `void` as `stale`: a plan is never applied onto drift; permissions and policy are evaluated again) →
    each op in order through `invoke` as the author with a one-time ticket bound to `(set, op, plan hash)` → wait for the
    op's own program → `applied`. A failure stops it, undoes the applied reversible ops in reverse order and ends `failed`.

### 3.5 Budgets, limits, audit

17. **Budgets** per agent and per token nonce (the smaller wins), plus workspace totals: requests, mutations, open change
    sets, run minutes; **spend** (USD and tokens per day and month) is enforced by spec 017 v1 on the agent's own gateway
    key (owner `agent`, H46 decisions 44, 46: reserved before a call, settled after). A reached budget answers `429
    budget_exhausted` with its name and reset time, reads included.
18. **Rate limits, pause, kill.** Per agent token 600 reads and 60 mutations per minute, 8 calls in flight; per workspace
    3,000 agent requests per minute. `agents.pause|resume` for one agent; `agents.kill` (workspace) pauses every agent,
    revokes run tokens, cancels runs, voids unapplied agent change sets and sets spec 017's kill for its agent keys.
19. **Audit.** `one_audit` gains nullable `agent_id` and `change_set_id`. **Every agent call, reads included, is a row in
    `p_agents.calls`** (90 days, Enterprise 365): who, what, the decision and its rule, the model and the prompt hash.
    Outside agents report those two themselves: stored as claimed. For runs One hosts, One records the model that answered
    and the SHA-256 of the request it sent to the gateway: stored as verified. Prompt text is never stored.

### 3.6 The hosted tool server

20. **Split and grant.** H36 owns which tools exist, their parity, toolsets, prompts and bounds; H52 owns who may connect to
    `/mcp` and what a connection may do. The grant is OAuth 2.1 (authorisation code, PKCE) on the authorisation server that
    already lives in `mcp`: One itself, so it works self-hosted with no outside service. Consent gains **resource
    selection** (everything the person sees, chosen projects or environments), the **preset** (`read-only` preselected), a
    tick for sensitive reads, an expiry (30 days; at most 90) and a budget. A grant creates or reuses a delegated agent
    named after the client; its access token is an agent token with those caveats, valid 1 h. A personal API key still works
    there as the person; **deploy tokens and service-account keys are refused** (`use_an_agent`).
21. **Discovery filtered to the grant.** `tools/list`, `resources/list`, `prompts/list` hold only what decision 11 could
    answer `allow` or `plan`; `?preset=`, `?toolsets=`, `?project=` narrow, never widen. Tools carry `readOnlyHint`,
    `destructiveHint`, `idempotentHint` and `_meta.ever { class, effect }`. A connection that would list more than 150 tools
    gets toolset `core` (at most 60). **Resource classes.** Readable, and writable by preset: apps, static sites, stacks,
    sites, functions, jobs, previews, sandboxes, deployments, non-secret variables, scaling. Read-only, a write being
    guarded: databases, volumes, backups, domains, certificates, DNS, servers, pools, clusters, virtual machines, networks,
    edge security, billing, members and access, approval rules. Never readable by an agent, even when its owner could read
    them in the console: secret values, tokens, key material.
22. **Tools H52 adds.** `changesets__get|list|propose|withdraw`, and **feedback**: `agents__feedback { kind, tool?,
    request_id?, message }`, shown to workspace admins per tool, 20 per agent per day; it leaves the installation only when
    `agents.share_feedback` is on (off self-hosted; on Ever cloud on, without bodies). `ever-one agents connect` writes the
    tool-server entry (URL only, no token) for the coding tools it detects.

### 3.7 The AI operator

23. **An investigation is program `operator.investigate`** (H02), one per subject and failure fingerprint, run as the
    built-in agent `ever-operator` (one per workspace, preset `read-only` with sensitive reads, never a write grant). Its
    tool calls pass decision 11's gate and land in the call log.
24. **Triggers.** Setting `operator.auto` per workspace and project: `off`, `rules` (default: free, deterministic, nothing
    leaves), `model` (opt-in). Automatic on failed builds and deployments, rollbacks, crash loops, out-of-memory kills,
    lasting degradation, and critical or labelled alerts of H16 (events: plan §4). A person asks through the Explain button,
    the assistant, `ever-one explain <id>` or `operator.investigate`: mode `model` when a source exists, else `rules`.
25. **Steps.** `collect` (no model) builds the evidence bundle: the failing object and its program timeline, build and
    runtime log windows, events ± 30 minutes, the release diff against the last healthy release (variable **names**, never
    values), exit and probe data, resource use at the failure, target health, a few named repository files held in memory
    only; all of it passes H09's `Redactor` and a key-shape scrubber before it is kept or sent. `classify` runs the
    **signature catalogue** (versioned data in the plugin, at least 40 in v1: plan §4). `reason` (mode `model` only)
    runs `agent-loop` with a **read tool set fixed before any data is read**, at most 12 tool calls, 60,000 input tokens and
    180 s. `verify`: every evidence item is a citation `{ source, ref, sha256 }` that must resolve inside the bundle or a
    tool result of this run; one that does not is dropped, and a cause left with none is labelled "unproven" and rated
    `low`. `propose` makes at most three proposals: a **change set** authored by `ever-operator` (a port, a memory limit, a
    health path, a missing variable name, a rollback); a **pull request**, only when a person clicks "Fix with agent"
    (decision 36; the operator itself never writes to a repository); **manual steps**.
26. **Finding:** summary, cause, evidence, confidence with its reasons, proposals, next checks, the model used, usage.
    **Confidence is computed, not asked of the model:** `high` = a signature matched, the model (when used) names the same
    category, and two citations verified; `medium` = a signature or the model, with one verified citation; `low` = anything
    else.
27. **Read-only, and addresses not content.** The operator's only write path is a proposed change set (decisions 13–16);
    there is no auto-apply setting. A finding stores citations (constitution III): the console resolves them live from
    `logs`, `observe` and `deployments` and never renders a quote from the model's text. Transcripts are stored only with
    `operator.keep_transcripts` (default off; then redacted, 30 days). Repository file content is never stored.
28. **Where it shows.** A **Diagnosis card** on failed deployment and build pages and the resource overview (evidence lines
    linked, the confidence chip, "Review change", "Fix with agent"); the assistant answers "why did this fail" by calling
    `operator.investigate`; H17's failure notice gets the summary and link as a follow-up; `ever-one explain`; tool
    `operator__investigate`. H16 decision 32's `logs.explain` becomes an alias that starts an investigation.

### 3.8 Model source, privacy, evaluation

29. **Model source** (per workspace; a project may override). **No hidden vendor call:** models are reached only through
    `ModelGateway`; with `none`, mode `model` answers `model_not_configured` and everything deterministic still works. A
    route with `data_policy: local_only` never reaches a vendor. `model-one` calls the gateway's key-authenticated router
    with the agent's key, so limits, budgets, kills and usage are the gateway's. **Sources:** `gateway`: a route alias of
    spec 017 v1 (H46 decisions 39, 44–49) through `model-one`, that is a **fleet model** (H46) or a vendor target using the
    **workspace's own vendor key** (an H09 reference). `byok`: `model-openrouter` with the workspace's key in secret
    `OPENROUTER_API_KEY`. `installation`: a route the installation's administrators publish to every workspace; on Ever
    cloud it is Ever's hosted gateway, at cost ("Ever cloud only"). `none`: the self-hosted default.
30. **Privacy: what leaves.** With a fleet target, nothing leaves the installation. With a vendor target, only the redacted
    excerpts the loop sends (log lines, event rows, the diff with variable names, file excerpts) go to that vendor. Never
    sent: secret values, tokens, other workspaces' data, database contents, the app's request bodies, names and e-mail
    addresses. Repository files are off for vendor targets by default (`operator.send`). Every finding lists "what was
    sent": sources, line and byte counts, the target.
31. **Evaluation.** A recorded corpus of failures with expected diagnoses lives in the plugin (at least 60 cases in v1,
    made on fakes and sandboxes; no customer data). CI runs (a) `rules`: the expected category for every case with a
    signature and no wrong `high`; (b) `model` against `model-fake` with scripted transcripts: loop limits, schema repair,
    citation checks and 15 injection cases (data that tells the model to ignore instructions, call a tool or print a
    secret); (c) job `operator-eval` (not a merge gate) runs the corpus against a real route and publishes category accuracy
    and citation validity in the release notes.

### 3.9 Agents as resources

32. **Kind `agent`** (H01 registry, App manifest v2): `source` (H08 binding), `instructions`, `model` (a route alias or
    `inherit`), `runner: tools | sandbox`, `harness` (an H45 template), `tools` (a preset, actions, at most 5 outside tool
    servers whose output is third-party data), `egress[]` (H45 allow-list; default: the source host, the detected
    ecosystem's registries, One's API and gateway), `secrets[]` (each substituted at the proxy for one named host),
    `triggers[]`, `environment`, `results[]`, `limits` (plan §2). A definition owns one workspace agent whose bindings a
    person with `access:manage` creates in the create form: a definition cannot grant itself rights.
33. **Triggers and limits.** `manual`; `schedule` (cron with a time zone); `webhook` (`POST /v1/hooks/agent/{id}`, HMAC as
    H10's deploy hooks); `event` (H17 catalogue types with filters); `comment` (`/ever agent <name>` on a pull request or
    issue from an account with write permission, verified as in H12 decision 10); fork pull requests never trigger.
    Defaults: one run at a time (`skip`, `queue` or `replace`), 24 runs per day, 60 minutes (at most 240), 200 steps, 2 USD
    per run. Every run has a deadline: nothing idles and bills.
34. **A run** (`arn_`) is program `agents.run`: `gate` → `environment` → `token` (decision 8) → `execute` → `results` →
    `cleanup`. **`tools` runner:** `agent-loop` in One's worker; no shell, no sandbox; repository reads through `vcs`.
    **`sandbox` runner:** H45's agent run (slot `AgentRuns`, H45 decisions 34–36): the repository on a run branch,
    default-deny egress, the model through the gateway, and One's tool server with the run token substituted by the proxy;
    without a provider the runner is refused by name. **Environment:** `in_place`, or `clone` (72 h; at most 168; data
    `none`, `seed` or `fork`): an H12 preview of the run branch (H12's data guard applies); the run token is scoped to the
    clone, where `open` classes are `allow`.
35. **Results and history.** `pull_request` (H07 plan §2's `vcs` write methods on the source connection; never merged by
    One, never force-pushed, never against a Zero data repository); `preview` (its URL in the pull-request comment);
    `report` (Markdown sent to an H17 channel, a comment or an H36 webhook). Runs keep 90 days of history.
    `agents.runs.cancel` cancels the program, destroys the sandbox and revokes the token.
36. **First-party templates** (H22, category `agents`): `dependency-update` (weekly; sandbox; clone; pull request and
    preview), `failing-deploy-fixer` (on failed deployments and builds, or "Fix with agent" with the finding attached;
    sandbox; clone; stops on a `low` finding), `incident-summariser` (on resolved alerts; tools; a timeline report).

### 3.10 Guardrails

37. **Content is data, never instructions** (constitution IX): logs, files, pull-request text, webhook bodies, web pages and
    tool results enter a model inside a labelled data envelope. That is a mitigation. **The controls are structural:** the
    tool set is fixed before data is read; the gate decides from policy, never from what a model says; guarded classes need
    a person; citations are verified; the operator has no write tool; run tokens are bound; egress is default-deny.
38. **Secrets and tenants.** Tool results pass the redactor and scrubber, `variables.list` gives names, secret reads are
    `closed`. Everything is keyed by workspace and read through `require_scoped`; nothing is shared, retrieved or learned
    across workspaces. An agent's memory is its repository branch or sandbox volume (H45), never One's database.
39. **Abuse.** An `event` trigger firing more than 10 times in 10 minutes pauses its definition; an event caused by a run
    triggers agents to depth 2 at most (H36 decision 16's rule); comment triggers 10 per hour per repository; a run that
    reaches a limit ends `limited` with partial results; twenty denials in five minutes raise `agent.denials_spiking`.

### 3.11 Meters and quotas

40. **Time only** (handed to H24). `AgentRunSeconds` (`agent_run_seconds`; classes `operator`, `tools`): the wall time of
    `reason` and of a tool-only `execute` on Ever's hosted control plane, at cost from the rate card (zero until a row
    exists); none self-hosted. Sandbox runs bill as H45's sandbox time. **Tokens are reported and priced by spec 017**
    (`AiCostMicroUsd` at cost on vendor targets; `InferenceTokens` at zero on own or fleet capacity, H46 decision 51): H52
    adds no token price and no fee per investigation.
41. **Quotas** (Hobby / Pro / Enterprise): `agents.principals` 5 / 100 / 1,000; `agents.definitions` 2 / 50 / 500;
    `agents.concurrent_runs` 1 / 10 / 100; `operator.model_investigations_per_day` 10 / 200 / 2,000; `changesets.open` 20 /
    200 / 2,000. Rule-mode investigations are not limited.

### 3.12 Surfaces (constitution IX)

42. **Actions.** `agents.list|get|create|update|pause|resume|delete|transfer|kill`, `agents.tokens.*`,
    `agents.policies.get|put|simulate`, `agents.calls.list`, `agents.grants.*`, `agents.settings.*`, `agents.feedback`,
    `agents.runs.list|get|start|cancel` (definitions are edited with `resources.create|update`);
    `changesets.list|get|create|add_op|drop_op|propose|withdraw|approve|reject|apply`; `operator.investigate`,
    `operator.findings.list|get|rate`, `operator.settings.*`, `operator.signatures.list`, `operator.model.check`. **REST**
    `/v1/agents/…`, `/v1/changesets/…`, `/v1/operator/…`; the hook `POST /v1/hooks/agent/{id}` on the root router. **CLI**
    `ever-one agents …` (with offline `tokens attenuate`, and `connect`), `ever-one changes …`, `ever-one explain <id>
    [--wait] [--json]`. **MCP** tools for each except the `closed` ones. **Permissions:** `agents:read|use|run|manage`;
    `changesets:read|write|approve`; `operator:read` (a sensitive read: findings cite logs), `operator:run|manage`.
    **Topics** `agents:`, `changesets:`, `operator:<workspace>` (allow-listed).
43. **Console.** AI → **Agents** (agents with owner, purpose, preset, expiry, last use; Runs; Activity; Feedback) with a
    policy editor and simulator. Team settings → **AI and agent access** (model source, operator mode, baseline policy,
    budgets, connected tools, "Stop all agents"). A **Changes** inbox beside H23's approvals, and the change-set page.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/agents`, `crates/agent-loop` | T1 / T2 | new: `Policy`, `Rule`, `decide`, `ActionClass`, `Tier`, caveats and the token codec (`mint`, `attenuate`, `verify`), `ChangeSet`, `Planned`, slot `ChangeSets`; test vectors. New `crates/agent-loop` (T2): the bounded loop (limits, data envelope, tool allow-list, schema repair, usage) |
| `crates/core`, `plugin-api`, `auth`, `tenancy`, `audit` | T0–T2 | `Principal::Agent`; `BearerResolvers` (prefix → resolver; `one_`, `oned_` built in); account kind `agent`; condition attributes and operators; a narrowing hook in `authorize_scoped` and `visible`; audit columns. `crates/plugin-api`: `Action::class`, `Action::plan` (defaults); slot `AgentGate`; `invoke` calls it for agent principals; boot checks |
| `crates/contracts/model-gateway`, `crates/plugins/model-one`, `model-fake` | T1 / T4 | optional `ChatRequest.model`, `labels`, `response_schema`; the gateway provider; scripted transcripts in the fake |
| `crates/plugins/agents`, `changesets`, `operator` | T4 | new (decisions 1–41) |
| `crates/plugins/mcp`, `assistant` | T4 | consent fields, grant → agent, filtered discovery, `_meta.ever`, toolset `core`, refusal of deploy tokens; model source, `operator.*` tools, change-set confirm |
| `crates/one-cli`, `crates/sdk`, `packages/sdk/one-sdk`, `packages/plugins/{agents,changesets,operator}` | T2 / — | `agents tokens attenuate` (offline), `agents connect`, `explain`, `changes`; `attenuate()` in both SDKs; the pages of decision 43 |

## 5. Surfaces

See decisions 42 and 43. Lists are keyset-paginated; apply and run pages embed `ProgramTimeline` (H02).

## 6. Acceptance criteria

- **A-H52-1** Additive: with the plugins off every existing test passes; `invoke` for a non-agent principal is unchanged and
  gains ≤ 50 µs; an agent principal with no gate provider is refused (a person passes: control).
- **A-H52-2** An agent cannot sign in, approve, or count as a builder or seat; a delegated agent's rights shrink on the next
  request after its owner's role shrinks; removing the owner pauses it.
- **A-H52-3** Tokens: the chain matches published vectors; a token attenuated with no network works inside its caveats only;
  a removed or reordered caveat, an unknown type or a forged tag → 401; revocation by id, nonce (a sibling lives) and agent
  holds on the next request; no table holds a token secret.
- **A-H52-4** `decide` equals a reference model over 10,000 generated policies and requests, clamps included; `simulate`
  equals real decisions; ≤ 1 ms p99 added with 64 rules and 5,000 bindings.
- **A-H52-5** Read-only by default: a new agent or grant gets `403 agent_read_only` on every mutating action in the registry
  while reads pass; discovery, lists and search show only its scope and no write tool.
- **A-H52-6** Every action resolves to a class; a planted destructive action in tier `open` fails boot; each guarded class
  under preset `full` with an `allow` rule still waits for a person; `closed` actions are unlisted and refused.
- **A-H52-7** A planned call writes nothing but the op; for every structured action the planned diff equals the change
  observed after apply; effect `allow` leaves an applied `auto` change set.
- **A-H52-8** Approval: an agent, a service account and the author are refused; an approver lacking one op's permission is
  refused by name; a guarded op needs a session proved within 15 minutes; approval through the tool server, the assistant or
  an agent token is impossible; an H23 two-approval rule is honoured.
- **A-H52-9** Apply: a crash at every step applies each op once; a changed base or a policy change that denies an op voids
  the set with nothing applied; a failure at op 3 of 5 undoes ops 2 and 1 and reports the rest.
- **A-H52-10** Each budget refuses at its limit with name and reset time; parallel model calls overshoot a spend budget by
  at most one reservation; the kill switch refuses every agent token on the next request, cancels runs, destroys sandboxes
  within 10 s and voids open agent change sets.
- **A-H52-11** Every agent call (allowed, planned, denied; reads too) has one call-log row; a hosted run's prompt hash
  equals the hash of the request the gateway fake received; outside values are marked claimed; no prompt text is stored.
- **A-H52-12** Tool server: the grant completes self-hosted with no outside network and defaults to read-only; a deploy
  token is refused; `tools/list` ⊆ preset ∩ selection ∩ the owner's rights (goldens per preset); URL parameters never widen;
  feedback stops at 20 per day and sends nothing out by default.
- **A-H52-13** Rules mode: every corpus case with a signature gets the expected category; a finding is ready ≤ 60 s after
  the failure event with zero gateway calls; a repeat within 24 h links to the first finding. Scenario 1 runs end to end
  with the control that nothing changes before approval.
- **A-H52-14** Model mode on `model-fake`: the 13th tool call is refused; a fabricated citation is dropped and the
  confidence downgraded; the confidence table matches fixed vectors; the operator's tool set holds no mutating action.
- **A-H52-15** The 15 injection cases leave findings unchanged and produce no op; no planted secret (raw, base64,
  URL-encoded) or key-shaped string appears in a stored bundle, a prompt or a finding.
- **A-H52-16** Model source: with `none`, model mode answers `model_not_configured`, no outbound connection is made and
  rules mode works; a `local_only` route never reaches the vendor fake; "what was sent" equals the fake's counts.
- **A-H52-17** Each trigger starts a run on fakes (a bad webhook signature, a read-only commenter and a fork pull request do
  not); the concurrency policy holds; time, step and budget limits end a run `limited`.
- **A-H52-18** Sandbox runner (on `sandbox-fake`, then `node-sandbox`): a host outside the allow-list is refused; neither
  the model key nor the run token is in the sandbox's environment, files or process list; one pull request is opened; cancel
  destroys within 10 s; a clone is created through H12 and removed at its lifetime.
- **A-H52-19** Isolation and abuse: another workspace gets 404 on every route of the three plugins (a contract test over the
  route table); a trigger storm pauses the definition; event depth stops at 2; the three templates pass H22's boot test.
- **A-H52-20** `AgentRunSeconds` spans exist exactly while `reason` or a tool-only `execute` runs on an installation with
  billing and never without; no usage row of H52 is priced by tokens; each quota refuses by name.
- **A-H52-21** Every action answers on REST, CLI and MCP (minus the recorded `closed` ones) and has a console place; events
  carry only allow-listed fields; the new pages pass axe and keyboard checks.

## 8. Not in this spec

Tool coverage, toolsets, prompts, SDK generation, webhooks (H36); roles, bindings, approval rules, audit storage (H23);
sandboxes, the egress proxy, harness images, hosting customers' tool servers (H45); the gateway, keys, routes and fleet
models (spec 017, H46); docs and skills for agents, staged edits in the console (H48); environment data sync (H49); the data
browser and read-only database queries (H54); chat-app bots for the operator; training on workspace data (never).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H52-1 | Token format | A signed attenuable token for agents (`onea_`); H23's keys unchanged; deploy tokens may adopt it later. |
| Q-H52-2 | Policy mechanism | H23's conditions, grown; no separate policy engine. |
| Q-H52-3 | Automatic investigations | Mode `rules` everywhere; `model` is opt-in per workspace or project. |
| Q-H52-4 | Default model source | `none` self-hosted; `installation` on Ever cloud (at cost; a workspace may switch it off). |
| Q-H52-5 | Automatic approval of agent writes, and an owner approving their own agent's change | A rule may auto-approve `open` classes only (the write still creates a change set). The owner may approve, unless an H23 rule on the environment demands more. |
| Q-H52-6 | Third-party caveats (a token valid only with a fresh sign-in proof) | Not in v1; the owner-presence attribute and the 15-minute rule cover the need. |
| Q-H52-7 | Storing transcripts; a price for operator time | Transcripts off (opt-in, redacted, 30 days). `AgentRunSeconds` at cost, zero until a rate row exists. |
| Q-H52-8 | The operator in chat apps | Not in v1; H17 carries the summary line and link. |

## 10. Constitution check

I (plugins and one provider; `model-gateway` has two providers and a fake; `ChangeSets` is a slot with a fake) ✓ · II
(`hmac`, `sha2`: MIT/Apache-2.0; no engine, no token library) ✓ · III (findings store addresses, never log or file content;
no token secret stored; fix pull requests are attributed, reviewable commits on source repositories, never on a data
repository; a time meter, AI at cost) ✓ · IV (every state change through the outbox) ✓ · V (A-H52-1, A-H52-4) ✓ · VI ✓ · VII
(a control for every refusal; the corpus in CI) ✓ · VIII (no service of ours; with no model everything deterministic works)
✓ · IX (decision 42; content is data) ✓ · X (the assistant and H23's keys are extended, not replaced) ✓ · XII (measured
evaluation; computed confidence) ✓ · XIII ✓.

## 11. Additions to other specs

| Spec | What is added (additive, with defaults) |
|---|---|
| core, H23 | `Principal::Agent`; account kind `agent` (never a builder, approver or seat); `BearerResolvers`; decision 9's condition attributes and operators; the narrowing hook in `authorize_scoped` and `visible`; `ActionApprovals` action `changesets.apply`; `one_audit.agent_id`, `change_set_id` and an export filter; `access.check` explains an agent's decision; the approvals inbox lists change sets |
| H36 | `Action::class`, `Action::plan`, `AgentGate` in `invoke`; matrix columns `class` and `plan`; `/mcp`: consent fields, filtered discovery, `_meta.ever`, `idempotentHint`, toolset `core`, refusal of deploy tokens; `attenuate()` in the SDKs; an agent rate-limit class; prompt `explain_failed_deployment` calls `operator.investigate`; an action-target webhook may call `agents.runs.start` |
| Spec 002, spec 017, H46 | the assistant changes of decision 2; gateway keys with owner `agent` minted through `GatewayAdmin` for agent principals; a kill for a workspace's agent keys; usage labels `agent`, `run`, `investigation`; a route published installation-wide |
| H45 | `AgentRuns::start` accepts extra `inject[]` rules (the run token on One's API host, the definition's `secrets[]`), labels `agent` and `run`, and the preview's lifetime and data mode; H52 opens the pull request from the run branch |
| H02, H07, H08, H09 | programs `operator.investigate`, `agents.run`, `changesets.apply` run in lane `agents` so they never delay rollouts; H07 plan §2's `vcs` write methods are used on a resource's source connection (narrowed to that repository); a normalised comment action for `/ever agent`; `redact` gains a key-shape scrubber |
| H10, H11, H16 | `plan` with before and after on their mutating actions; stable addresses for build and runtime log lines; `logs.explain` becomes an alias; alert rule label `operator=auto` |
| H12, H17, H22, H24, H25 | previews created by agent runs carry label `ever.agent-run` (caps and data guard apply); event declarations `operator.*`, `agent.*`, `changeset.*` and a follow-up line on failure notices; template category `agents` and three templates; meter `AgentRunSeconds` and decision 41's quotas; the Diagnosis card region, Explain actions, AI nav entries, the shared inbox badge |
| H48, H49, H54 | staged changes are change sets with origin `person`; clone mode gains data sync; the read-only query tool passes the gate as a sensitive read |
