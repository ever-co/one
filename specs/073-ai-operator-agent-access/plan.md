# Plan H52: AI operator and agent access

Spec: [spec.md](spec.md). Constitution check: spec §10. Needs H23 (bindings, conditions, `ActionApprovals`) and H36's
MCP surface (H36 plan phase 8). Source `gateway` needs spec 017 v1 (H46 plan phase 4); runner `sandbox` needs H45's
`AgentRuns`; the operator reads through H10, H11 and H16 actions. A missing piece narrows one feature (named in §8),
never the rest.

## 1. Data model

```sql
-- core and p_mcp (expand-only)
ALTER TABLE one_accounts DROP CONSTRAINT one_accounts_kind_check,
  ADD CONSTRAINT one_accounts_kind_check CHECK (kind IN ('person','service','agent'));
ALTER TABLE one_audit ADD COLUMN agent_id TEXT, ADD COLUMN change_set_id TEXT;   -- + index (workspace_id, agent_id, at DESC)
ALTER TABLE p_mcp.grants ADD COLUMN agent_id TEXT, ADD COLUMN preset TEXT, ADD COLUMN selection JSONB,
  ADD COLUMN sensitive BOOLEAN NOT NULL DEFAULT false, ADD COLUMN budget JSONB;

-- p_agents (every table carries workspace_id; timestamps omitted here)
CREATE TABLE p_agents.agents (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, account_id TEXT NOT NULL REFERENCES one_accounts(id), name TEXT NOT NULL,
  owner_account_id TEXT NOT NULL, purpose TEXT NOT NULL CHECK (length(purpose) BETWEEN 1 AND 280),
  mode TEXT NOT NULL CHECK (mode IN ('delegated','workspace')),
  origin TEXT NOT NULL CHECK (origin IN ('manual','grant','definition','system')), preset TEXT NOT NULL DEFAULT 'read-only',
  grant_id TEXT, resource_id TEXT, gateway_key_sealed BYTEA, expires_at TIMESTAMPTZ, paused_at TIMESTAMPTZ, pause_reason TEXT,
  last_used_at TIMESTAMPTZ, created_by TEXT NOT NULL, deleted_at TIMESTAMPTZ      -- UNIQUE (workspace_id, name) while not deleted
);
CREATE TABLE p_agents.tokens (id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, key_id SMALLINT NOT NULL, label TEXT,
  root_caveats JSONB NOT NULL, expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ);        -- no secret column
CREATE TABLE p_agents.revoked_nonces (token_id TEXT, nonce BYTEA, revoked_at TIMESTAMPTZ, PRIMARY KEY (token_id, nonce));
CREATE TABLE p_agents.policies (id TEXT PRIMARY KEY, agent_id TEXT /* NULL = baseline */, version INT NOT NULL,
  timezone TEXT NOT NULL DEFAULT 'UTC', rules JSONB NOT NULL, active BOOLEAN NOT NULL);         -- one active per agent
CREATE TABLE p_agents.budgets (subject TEXT, key TEXT, period TEXT, cap BIGINT, PRIMARY KEY (subject, key));
CREATE TABLE p_agents.budget_usage (subject TEXT, key TEXT, period_start TIMESTAMPTZ, used BIGINT, PRIMARY KEY (subject, key, period_start));
CREATE TABLE p_agents.calls (                      -- monthly partitions; no prompt text, no arguments
  at TIMESTAMPTZ NOT NULL, id BIGINT GENERATED ALWAYS AS IDENTITY, workspace_id TEXT NOT NULL, agent_id TEXT NOT NULL,
  owner_account_id TEXT, token_id TEXT, nonce BYTEA, source TEXT, action TEXT NOT NULL, class TEXT, project_id TEXT,
  environment_id TEXT, resource_id TEXT, effect TEXT NOT NULL, rule TEXT, result TEXT NOT NULL, request_id TEXT, session TEXT,
  run_id TEXT, investigation_id TEXT, change_set_id TEXT, model TEXT, prompt_sha256 BYTEA, verified BOOLEAN, duration_ms INT
) PARTITION BY RANGE (at);
CREATE TABLE p_agents.runs (id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, resource_id TEXT NOT NULL, trigger JSONB NOT NULL,
  depth SMALLINT NOT NULL DEFAULT 0, status TEXT NOT NULL, environment JSONB, sandbox_run_id TEXT, program_id TEXT,
  token_id TEXT, usage JSONB, results JSONB, started_at TIMESTAMPTZ, ended_at TIMESTAMPTZ);
CREATE TABLE p_agents.run_steps (run_id TEXT, seq INT, kind TEXT, name TEXT, effect TEXT, detail JSONB, PRIMARY KEY (run_id, seq));
-- also: hooks (id, resource_id, secret_sealed), feedback (id, agent_id, kind, tool, request_id, message),
--       settings (workspace_id, project_id, settings JSONB): the same shape in p_operator.settings

-- p_changesets
CREATE TABLE p_changesets.change_sets (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT, environment_id TEXT,
  title TEXT, author JSONB NOT NULL, agent_id TEXT, origin TEXT NOT NULL, status TEXT NOT NULL, auto BOOLEAN NOT NULL DEFAULT false,
  apply_mode TEXT NOT NULL DEFAULT 'on_approval', base JSONB NOT NULL DEFAULT '{}', plan_hash TEXT, session TEXT, short_code TEXT,
  finding_id TEXT, program_id TEXT, result JSONB, expires_at TIMESTAMPTZ NOT NULL);  -- UNIQUE (agent_id, session) WHERE draft
CREATE TABLE p_changesets.ops (id TEXT PRIMARY KEY, change_set_id TEXT NOT NULL, seq INT NOT NULL, action TEXT NOT NULL,
  input JSONB NOT NULL, sealed_fields BYTEA, class TEXT NOT NULL, scope JSONB NOT NULL, diff JSONB NOT NULL, reversible BOOLEAN,
  undo JSONB, status TEXT NOT NULL DEFAULT 'planned', audit_id TEXT, UNIQUE (change_set_id, seq));
CREATE TABLE p_changesets.approvals (change_set_id TEXT, account_id TEXT, decision TEXT, comment TEXT, plan_hash TEXT,
  session_proved_at TIMESTAMPTZ, PRIMARY KEY (change_set_id, account_id));
CREATE TABLE p_changesets.tickets (ticket_hash BYTEA PRIMARY KEY, op_id TEXT NOT NULL, plan_hash TEXT NOT NULL, used_at TIMESTAMPTZ);

-- p_operator
CREATE TABLE p_operator.investigations (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, subject_kind TEXT, subject_id TEXT,
  project_id TEXT, environment_id TEXT, resource_id TEXT, trigger TEXT, mode TEXT, fingerprint TEXT, status TEXT,
  program_id TEXT, sent JSONB, usage JSONB);                       -- index (workspace_id, subject_id, fingerprint, started_at)
CREATE TABLE p_operator.findings (id TEXT PRIMARY KEY, investigation_id TEXT NOT NULL, summary TEXT, category TEXT,
  statement TEXT, signature TEXT, confidence TEXT, confidence_reasons JSONB, evidence JSONB, proposals JSONB, next_checks JSONB,
  model JSONB, duplicate_of TEXT, rating TEXT, rating_note TEXT);
CREATE TABLE p_operator.transcripts (investigation_id TEXT, seq INT, role TEXT, content TEXT, expires_at TIMESTAMPTZ);
```

The evidence bundle is program state (H02) made of addresses and hashes; its text is read again through `logs.query`,
`builds.logs` and `deployments.diff` when a step needs it. `p_operator.transcripts` fills only with `keep_transcripts`.

## 2. Contracts

- **Token codec** (`crates/contracts/agents::token`): `onea_` + base64url (no padding) of `0x01 ‖ key_id (u8) ‖ id (26
  bytes) ‖ n (u8) ‖ n × (len u16 ‖ caveat) ‖ tag (32)`. `K[key_id]` = HKDF-SHA256 of the sealing key (`crates/crypto`) with
  info `one/agents/tokens/v1`. `root = HMAC(K, "onea" ‖ id)`, `tag₀ = HMAC(root, id)`, `tagᵢ = HMAC(tagᵢ₋₁, caveatᵢ)`.
  `mint`, `attenuate(token, caveat) → token` (pure, no I/O), `verify(K, token) → Caveats` (constant-time, `subtle`); at most
  16 caveats and 2,048 bytes. Vectors run in the Rust and TypeScript tests.
- **Caveats** (canonical JSON, one key each; repeats intersect): `exp`, `nbf` (unix seconds), `projects`, `environments`,
  `resources` (id lists), `actions` (names or globs), `classes`, `readonly`, `cidrs`, `aud` (`api`, `mcp`, `run:<arn>`),
  `max_requests`, `max_micro_usd` (counted per nonce in `budget_usage`), `nonce` (16 random bytes).
- **Policy:** `Policy { timezone, rules: Vec<Rule { effect, when, note }> }`; `when` is H23's `Condition` with attributes
  `action`, `action.class`, `action.readonly`, `action.destructive`, `source`, `run.trigger`, `time.hour`, `time.weekday`,
  `budget.requests_left_pct`, `budget.spend_left_pct`, `change.ops`, `owner.present`, operators `glob`, `lt`, `gte`.
  `decide(baseline, policy, preset, &Request) → Decision { effect, rule, reason }` applies the class clamp last.
- **Action seam** (`crates/plugin-api`): `fn class(&self) → ActionClass` and `async fn plan(&self, cx, input) →
  Result<Planned>` with defaults; `Planned { scope: AccessScope, diff: Opaque | Structured { before, after }, base,
  reversible, undo }`; slot `AgentGate { check(cx, action, input, planned) → Run | Planned(json) | Deny(problem);
  listable(cx, action) → bool }`. `invoke` for an agent: `agent_allowed` → `authorize` → `plan` → `check`.
- **Identity:** `Principal::Agent { account, workspace, token, owner, delegated }`; `crates/auth::BearerResolvers` (prefix →
  resolver; `agents` registers `onea_`); `crates/tenancy`: a `Narrower` hook that intersects an extra `ScopeFilter` in
  `authorize_scoped` and `visible`; a delegated agent is checked as its owner's account, then narrowed.
- **`ChangeSets` slot:** `plan_op(cx, session, op) → (chg, cho)`, `propose`, `get`, `ticket(op) → Ticket`, `redeem(ticket,
  cx, action, input_hash)`; a fake in the contract crate.
- **Models:** `ChatRequest { model, labels, response_schema }` (serde defaults); `model-fake` gains scripted responses and a
  request recorder; `model-one` posts to the gateway's key-authenticated router over loopback with the agent's `clk_` key
  (minted through `GatewayAdmin`, sealed in `p_agents.agents`).
- **`crates/agent-loop`:** `Loop { gateway, tools, limits, envelope }::run(system, task, cx) → Outcome { message, tool_log,
  usage, prompt_sha256[] }`. Each tool result is redacted, cut to 16 KiB and wrapped in the data envelope.
- **H45's `AgentRuns`** (consumed): `start`, `status`, `cancel`, events.
- **`agent.schema.json`** (kind `agent`; compiles to no workload): `instructions` ≤ 32 KiB inline or `file:` (default
  `.ever/agents/<name>.md`); `egress[]` ≤ 50 hosts; `secrets[]` and `triggers[]` ≤ 10; `limits { max_concurrent 1, on_busy,
  max_runs_per_day 24, max_run_minutes 60 (≤ 240), max_steps 200, budget_usd_per_run 2, budget_usd_per_month }`; webhook
  bodies and reports ≤ 64 KiB. Delegated-agent default budgets: 5,000 requests, 200 mutations and 5 USD per day.

## 3. Programs and consumers (H02, lane `agents`)

| Name | Kind | Steps |
|---|---|---|
| `changesets.apply` | program per change set (group `env:<id>`, queued) | `recheck` → per op: `ticket` → `invoke` → wait for its child program → mark; `on_fail`: undo reversible ops in reverse, list what was undone; a deployment an op starts gets the set's approvals copied when they satisfy H10's rule |
| `changesets.sweep` | schedule, 5 min; consumer of `agent.paused`, `agent.policy_changed` | expiry; void on pause, revocation or a policy change that now denies an op |
| `operator.on_event` | consumer of `build.failed`, `deployment.failed`, `deployment.rolled_back`, `deployment.rollback_failed`, `resource.crash_loop`, `resource.degraded` (5 min), `process.oom_killed`, `alert.firing` | settings → 30 s debounce → fingerprint (category guess + normalised first error line) → a repeat within 24 h links to the earlier finding → start (at most 3 per workspace: semaphore) |
| `operator.investigate` | program per (subject, fingerprint), supersede | `collect` → `classify` → `reason` (mode `model`; opens the `AgentRunSeconds` span) → `verify` → `propose` (`ChangeSets::plan_op` as `ever-operator`) → `publish` (`operator.finding_ready`) |
| `agents.on_trigger` | consumer of H17 events, schedules, the hook route, the comment action | match definitions → limits, storm and depth checks → start `agents.run` |
| `agents.run` | program per run (group per definition: `skip`, `queue` or `replace`) | `gate` → `environment` (`previews.create` through the action registry) → `token` → `execute` (`agent-loop`, or `AgentRuns::start` and its events) → `results` (`open_change_request`, comment, report) → `cleanup`; `on_cancel`: `AgentRuns::cancel`, revoke the token |
| `agents.housekeeping` | schedule, hourly; consumer of `access.changed` | expiry warnings at 14, 7 and 1 days, expiry and owner-lost pauses, call-log partitions, denial spikes |

## 4. The operator in detail

- **Bundle limits:** build log tail 400 lines; runtime log 200 lines around the first error-level line of each process (at
  most 4); events ± 30 minutes (at most 200); the diff against the last healthy release with at most 50 commits; at most 8
  repository files of ≤ 64 KiB; 512 KiB in total after redaction.
- **Scrubber**: PEM blocks, `Authorization` and `Cookie` values, URL user information, key-shaped strings.
- **Signatures:** `signatures/<id>.yaml` `{ id, version, category, match { all | any: [{ source: build_log | runtime_log |
  event | exit | probe | metric | diff, pattern | equals | gte }] }, evidence[], statement, fix { change_set { action, input
  } | manual[] } }`. v1 categories: `port_mismatch`, `health_path`, `health_timeout`, `oom_killed`, `missing_variable`,
  `image_not_found`, `image_pull_denied`, `arch_mismatch`, `build_oom`, `lockfile_mismatch`, `no_start_command`,
  `release_command_failed`, `migration_failed`, `database_unreachable`, `database_auth_failed`, `dns_not_pointing`,
  `certificate_not_issued`, `node_disk_full`, `quota_reached`, `unschedulable` (at least 40 signatures across them).
- **Read tool set** (mode `model`): `logs.query`, `observe.events.list`, `observe.metrics.query`,
  `deployments.get|list|diff`, `builds.get|logs`, `resources.get`, `resources.releases.get`, `programs.get|events`,
  `variables.list` (names and metadata), `sources.tree`, blob reads (at most 16 files), `domains.list`; 4,096 output tokens.
- **Finding** `finding.schema.json`; a citation is `{ source: log | event | diff | metric | program | commit | file, ref,
  sha256 }` and verification recomputes the hash of the addressed text.
- **`operator.model.check`:** three scripted steps (a tool call, its result, a schema answer) and a 32,000-token context.
- **Corpus:** `corpus/<case>/{bundle.json, expected.json, transcript.json}`; `ever-one operator corpus record` runs a
  failing scenario on `workload-fake` or `node-sandbox` and writes a case.

## 5. Frontend

`packages/plugins/agents`: Agents, the policy editor and simulator, Runs, Activity, Feedback, and the settings page "AI and
agent access". `packages/plugins/changesets`: the Changes inbox and the change-set page (per-op JSON diffs with secret
fields masked; an approve dialog with purpose, owner, model and guarded classes). `packages/plugins/operator`: the Diagnosis
card (H25 card region on deployment, build and resource pages), the Explain action (`resourceActions`), the findings list,
"what was sent". `packages/plugins/mcp`: the consent fields.

## 6. Tests

- **Unit:** token vectors (Rust and TypeScript), caveat intersection, `decide` against a reference model (10,000 cases), the
  class table, scrubber, signature matcher, confidence table, citation verifier.
- **Integration** (real Postgres; fakes for model, gateway, VCS, workload and sandbox): every scenario of spec §2; the gate
  enumerated over the whole action registry; crash injection in `changesets.apply`, `operator.investigate` and `agents.run`;
  the cross-workspace route test; planted-secret scans; zero outbound connections with source `none`.
- **Corpus** in CI (rules, and `model-fake` transcripts with the injection cases); `operator-eval` nightly, not a gate.
- **e2e:** the `/mcp` grant → filtered tools → a planned call → console approval → apply; scenario 1 on `node-sandbox`.
- **Load:** `ever-one loadtest agents`: 200 agent requests per second with 64-rule policies and 5,000 bindings, ≤ 1 ms p99.

## 7. Phases

1. `Principal::Agent`, `BearerResolvers`, `Action::class` and `plan`, `AgentGate`, the codec and `decide` (A-H52-1, 3, 4).
2. `agents`: principals, tokens, policies, budgets, call log, pause and kill, narrowing (A-H52-2, 5, 6, 10, 11).
3. `changesets`: plan, approve, apply, undo; structured `plan` on resources, variables and deployments (A-H52-7, 8, 9).
4. Tool server: grant, presets, discovery, feedback, `agents connect` (A-H52-12).
5. Operator in rules mode: bundle, signatures, findings, Diagnosis card, proposals, corpus (A-H52-13).
6. `agent-loop`, `model-one`, model mode, evaluation (A-H52-14, 15, 16). Without spec 017 v1: source `byok` only.
7. Agents as resources: kind, triggers, tools runner, templates (A-H52-17); the sandbox runner with H45 (A-H52-18).
8. Meters, quotas, isolation, surfaces, console, docs (A-H52-19, 20, 21).
