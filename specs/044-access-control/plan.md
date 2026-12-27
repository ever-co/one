# Plan H23: access control

Spec: [spec.md](spec.md). Constitution check: spec §8. Needs H01 (environments, resources) and H02; H10 for the
`DeployApprovals` slot and its `approve` step (the provider is unit-tested against H10's slot fake).

## 1. Data model

Core (`crates/tenancy`, `crates/auth`, `crates/audit`; schema `core`, expand-only migrations):

```sql
ALTER TABLE one_accounts ADD COLUMN kind TEXT NOT NULL DEFAULT 'person' CHECK (kind IN ('person','service'));
-- one_memberships.role is free text: 'guest' becomes a base role in code (roles::BASE_ROLES), and
-- one_roles' name CHECK adds 'guest' to its reserved names (a new CHECK constraint; no column changes)
CREATE TABLE one_groups (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
  name TEXT NOT NULL CHECK (name ~ '^[a-z][a-z0-9-]{0,40}$'), description TEXT, sso_group TEXT,
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), UNIQUE (workspace_id, name)
);
CREATE TABLE one_group_members (
  group_id TEXT NOT NULL REFERENCES one_groups(id) ON DELETE CASCADE, account_id TEXT NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('manual','sso')), added_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (group_id, account_id, source)
);
CREATE TABLE one_role_bindings (
  id TEXT PRIMARY KEY,                                         -- rb_<ulid>
  workspace_id TEXT NOT NULL REFERENCES one_workspaces(id) ON DELETE CASCADE,
  subject_kind TEXT NOT NULL CHECK (subject_kind IN ('account','group')), subject_id TEXT NOT NULL,
  grant_kind TEXT NOT NULL CHECK (grant_kind IN ('preset','level','custom_role')), grant_name TEXT NOT NULL,
  scope_kind TEXT NOT NULL CHECK (scope_kind IN ('workspace','project','environment','resource','target')),
  scope_id TEXT,                                               -- NULL only for 'workspace'
  condition JSONB, source TEXT NOT NULL DEFAULT 'manual' CHECK (source IN ('manual','invitation','support')),
  support_grant_id TEXT, expires_at TIMESTAMPTZ,
  created_by TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX role_bindings_subject ON one_role_bindings (workspace_id, subject_kind, subject_id);
CREATE INDEX role_bindings_scope ON one_role_bindings (workspace_id, scope_kind, scope_id);
CREATE TABLE one_invitation_bindings (invitation_id TEXT NOT NULL REFERENCES one_invitations(id) ON DELETE CASCADE,
  binding JSONB NOT NULL);
CREATE TABLE one_support_grants (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, staff_account_id TEXT NOT NULL, scopes JSONB NOT NULL,
  level TEXT NOT NULL CHECK (level IN ('viewer','operator')), reason TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('requested','approved','rejected','revoked','expired')),
  requested_at TIMESTAMPTZ NOT NULL DEFAULT now(), decided_by TEXT, decided_at TIMESTAMPTZ, expires_at TIMESTAMPTZ
);
ALTER TABLE one_api_keys
  ADD COLUMN kind TEXT NOT NULL DEFAULT 'personal' CHECK (kind IN ('personal','deploy','federated')),
  ADD COLUMN restrict JSONB, ADD COLUMN paused_at TIMESTAMPTZ,
  ADD COLUMN rolled_hash TEXT, ADD COLUMN overlap_until TIMESTAMPTZ,
  ADD COLUMN allowed_cidrs CIDR[], ADD COLUMN rate_limit_per_minute INT,
  ADD COLUMN expiry_warned_at TIMESTAMPTZ;
CREATE TABLE one_federation_rules (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, service_account_id TEXT NOT NULL REFERENCES one_accounts(id),
  issuer TEXT NOT NULL, audience TEXT NOT NULL, claims JSONB NOT NULL, created_by TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE one_audit ADD COLUMN project_id TEXT, ADD COLUMN environment_id TEXT, ADD COLUMN resource_id TEXT,
  ADD COLUMN source TEXT, ADD COLUMN request_id TEXT, ADD COLUMN client_net TEXT;
CREATE INDEX one_audit_scope ON one_audit (workspace_id, project_id, at DESC);
```

Plugins: `p_projects.projects.labels`, `p_resources.{environments,resources}.labels` (`JSONB NOT NULL DEFAULT '{}'`,
GIN indexes); `p_sso_oidc.configs.groups_claim TEXT DEFAULT 'groups'`; `p_teams.audit_exports (id, workspace_id,
destination jsonb, credentials_sealed, format, schedule, last_run_at, last_manifest_sha256, last_error)`.

`approvals` plugin (`p_approvals`):

```sql
CREATE TABLE p_approvals.rules (
  environment_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL,
  deployers JSONB, required_approvals INT NOT NULL DEFAULT 0 CHECK (required_approvals BETWEEN 0 AND 5),
  approvers JSONB NOT NULL DEFAULT '[]', self_approval BOOLEAN NOT NULL DEFAULT false,
  allowed_refs TEXT[], require_checks TEXT[], wait_minutes INT NOT NULL DEFAULT 0,
  recent_auth_minutes INT NOT NULL DEFAULT 0, freeze JSONB NOT NULL DEFAULT '[]', timeout_hours INT NOT NULL DEFAULT 72,
  applies_to TEXT[] NOT NULL DEFAULT '{deploy,promote,delete,rollout-wave,bulk-delete,restore}',
  rollback_without_approval BOOLEAN NOT NULL DEFAULT true,
  updated_by TEXT NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_approvals.requests (
  id TEXT PRIMARY KEY,                                         -- apr_<ulid>
  workspace_id TEXT NOT NULL, environment_id TEXT NOT NULL, action TEXT NOT NULL,
  release_id TEXT, plan_hash TEXT, deployment_ref TEXT NOT NULL, program_id TEXT,
  requested_by JSONB NOT NULL, reason TEXT,
  state TEXT NOT NULL CHECK (state IN ('pending','approved','rejected','expired','void','overridden')),
  expires_at TIMESTAMPTZ NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), decided_at TIMESTAMPTZ
);
CREATE TABLE p_approvals.decisions (
  request_id TEXT NOT NULL REFERENCES p_approvals.requests(id), approver TEXT NOT NULL,
  decision TEXT NOT NULL CHECK (decision IN ('approve','reject','override')), comment TEXT,
  session_auth_at TIMESTAMPTZ, at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (request_id, approver)
);
```

## 2. Contracts and evaluation

- `crates/core::ports`: `pub struct AccessScope {…}`; `async fn authorize_scoped(&self, p, ws, perm, scope) ->
  Result<()> { self.authorize(p, ws, perm).await }` (default).
- `crates/tenancy::levels`: `Level`, `Preset`, `fn grants(level, catalog) -> BTreeSet<String>` by verb table;
  `SENSITIVE_READS` = core list ∪ manifests' `sensitive_reads`.
- `crates/tenancy::bindings`: load `(role, bindings, groups)` for `(workspace, account)` in one query (CTE joining
  `one_group_members`); `fn effective(scope) -> BTreeSet<String>`: workspace grant ∪ ⋃ matching bindings (scope
  containment via the object's ancestry ids, condition evaluation, `expires_at`); then key narrowing
  (`scopes ∩ restrict`). `visible(…) -> ScopeFilter` and `ScopeFilter::sql_clause(alias) -> (String, Vec<Bind>)`.
- Reference model for A-H23-2: a deliberately naive evaluator in `crates/tenancy/tests/reference.rs` (sets of
  `(subject, token, object)` triples), compared on 10,000 generated cases.
- `crates/contracts/deploy`: H10's `DeployApprovals` answer gains `deny: Option<Problem>`, `recent_auth_minutes:
  u16`, `wait_minutes: u16` (additive, default none/0); new slot `ActionApprovals { async fn require(&self, q:
  &ActionQuery) -> ActionDecision }`, `ActionDecision = Allow | Deny(problem) | Pending { request_id }`.

## 3. Programs and schedules

| Item | Kind | Steps / cadence |
|---|---|---|
| `approvals.requirement` | `DeployApprovals` provider | find rule → `allowed_refs` and `require_checks` (else `deny`) → freeze (else `deny`) → deployer check → `{approvals, eligible, timeout, recent_auth_minutes, wait_minutes}`; H10 records the decisions |
| `approvals.require` | `ActionApprovals` provider | find rule for the action → freeze → create or reuse a request by `(subject, action, plan_hash)` → `Pending` |
| `approvals.decide` | action (action approvals; H10's `deployments.approve` calls the same validator) | record decision → count valid approvals (exclude requester, check approver level and `recent_auth_minutes`) → on threshold: `wait_minutes` timer → `approved` → `cx.signal(program, "wake")` |
| `approvals.expire` | schedule, every 5 min | pending past `expires_at` → `expired`, program woken to fail with `approval_expired` |
| `access.expire` | schedule, every 5 min | delete bindings and support grants past `expires_at` (audited) |
| `tokens.expiry_warn` | schedule, daily 08:00 UTC | 14/7/1-day `token.expiring` events, `expiry_warned_at` |
| `audit.export` | schedule, daily 02:00 UTC | stream rows of the previous UTC day → zstd → put object → manifest with chain → event |
| `federation.jwks` | cache | JWKS per issuer through `outbound::public`, 1 h TTL, refetch on unknown `kid` (max once per minute) |

## 4. Frontend

`packages/plugins/teams`: Access page (matrix of members/groups × projects/environments with preset chips; editor
drawer with scope picker, preset/level/custom role, condition builder, expiry), Groups, Service accounts (tokens list,
create token dialog showing `oned_…` once, federation rules), the Audit page (filters, live tail, export, scheduled
exports), "Why?" popover calling `access.check`. `packages/plugins/approvals`: environment Protection tab, Approvals
inbox (header badge via topic `approvals`), approval dialog (release diff from H10, comment, re-auth prompt when `recent_auth_minutes`
requires); deployment approvals and action approvals share the inbox.

## 5. Tests

Unit: level/preset grants, condition evaluation and SQL compilation equivalence (property), ScopeFilter.
Integration (real Postgres): reference-model property test (A-H23-2), scoped lists across every plugin's list route
(registry-driven), keys, service accounts, federation with a fake issuer, approvals with the H02 fake clock,
SSO group sync with `oidc-fake`, audit export into `s3-sandbox`, realtime re-authorisation. Budgets: 5,000-binding
seeded workspace. RBAC e2e job `e2e-roles` extended (constitution VII mandatory area).

## 6. Phases

1. Core: `AccessScope`, default method, levels, `guest`, bindings, groups, `authorize_scoped`, `visible`,
   `is_builder` (A-H23-1, 2, 5 partial, 13).
2. Plugins adopt scoped checks and filters (resources, deployments, logs, domains, compute, databases, catalog,
   app-tenants) + labels columns (A-H23-3, 10).
3. Keys and service accounts, deploy tokens, federation (A-H23-4, 5, 6).
4. `approvals` plugin and the gate (A-H23-7, 8).
5. SSO groups, realtime re-authorisation, support grants (A-H23-9, 12, 14).
6. Audit columns, views, exports (A-H23-10, 11).
7. Console, CLI, MCP, docs (`docs/platform/access.md`, `approvals.md`, `audit.md`) (A-H23-15).
