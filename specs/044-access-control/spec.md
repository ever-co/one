# Spec H23: Access control — scoped roles, conditions, protected environments, deploy tokens, audit

**Parents:** D-H0 ([H01](../022-resource-model/spec.md) §0; environments with `protected`, resources),
[H02](../023-durable-programs/spec.md) (waits and `wake`), [H03](../024-compute-targets/spec.md) decision 12 (the
rollout waits for approval), H10 (the approvals hook and deploy hooks), [H20](../041-per-tenant-apps/spec.md)
(rollout waves, bulk deletes), H17 (notifications), [architecture](../hosting/01-target-architecture.md) §10.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Role bindings** at workspace, project, environment and resource scope, for members, groups and service accounts | `crates/tenancy` (`one_role_bindings`), evaluated by `TenancyAuthorizer` |
| **Access levels and presets** (viewer, developer, deployer, operator, admin); custom roles usable at a scope; base role `guest` | `crates/tenancy::levels` |
| **Conditions** on labels and environment attributes; **labels** on projects, environments and resources | binding `condition`; `labels` columns in `projects` and `resources` |
| **Scoped checks and list filtering** for every plugin | `Authorizer::authorize_scoped` (default method), `Access::require_scoped`, `TenancyAuthorizer::visible` → `ScopeFilter` |
| **Groups** (team-level permission sets), synced from SSO group claims | `one_groups`, `one_group_members`; `sso-oidc` `groups_claim` |
| **Service accounts, deploy tokens and keyless CI federation** | `crates/auth` (`one_accounts.kind`, `one_api_keys.kind`), `teams` routes, `POST /v1/teams/token-exchange` |
| **Scoped personal API keys**: resource restriction, pause/resume, roll, expiry warnings | `crates/auth`, `account` |
| **Protected environments**: deployers, required approvals, allowed refs, required checks, timers, freezes, overrides | new plugin `approvals` (`p_approvals`): the provider of H10's `DeployApprovals` slot and of a new `ActionApprovals` slot |
| **Audit views and exports**: scope columns, source, filters, live tail, download, scheduled export with a hash chain | `crates/audit` (expand migration), `teams` routes and schedule |
| **Support access** that a workspace owner approves (no impersonation) | `one_support_grants` + time-boxed bindings |

## 2. User scenarios

1. **A developer deploys staging, not production (P1).** Dana has base role `guest` and a `developer`
   binding on project `shop`. She deploys `staging`; deploying `production` answers 403 "needs `deployments:deploy`
   on environment `production` of `shop`"; she can still read production's logs. *Test:* e2e on `workload-fake`.
2. **Scoped visibility (P1).** Dana lists projects and sees only `shop`; `GET` on another project's resource → 404;
   search, topics and MCP tools show the same set. *Test:* e2e with a planted project (an admin sees it, control).
3. **A production approval (P1).** `production` of `shop` requires 1 approval from group `leads`, not the requester,
   for releases from `main` only. A CI deploy waits in `approval`; Lee approves in the console (signed in 4 minutes
   ago); the rollout continues. A new commit voids the pending approval. *Test:* e2e with the fake clock.
4. **A deploy token in CI (P1).** An admin creates service account `ci-shop` with `deployer` on `shop` staging and
   production; the token `oned_…` deploys, cannot list secrets, cannot see other projects, and stops working the
   moment it is revoked. *Test:* e2e.
5. **Keyless CI (P2).** A GitHub Actions job exchanges its OIDC token for a 15-minute token because the trust rule
   matches `repository: acme/shop`, `ref: refs/heads/main`, `environment: production`. *Test:* fake issuer and JWKS.
6. **Groups from SSO (P2).** The team's identity provider puts Ana in `eng-payments`; at sign-in she joins group
   `payments`, which holds `operator` on resources labelled `team=payments`. *Test:* `oidc-fake` claims.
7. **Audit export (P1).** An admin filters the audit log to project `shop` for 30 days and downloads JSONL; a daily
   export lands in S3-compatible storage with a manifest chained to the previous day's. *Test:* `s3-sandbox`.
8. **Token hygiene (P2).** A personal key restricted to `shop` read-only; a warning 7 days before expiry; pause and
   resume; roll keeps the old secret valid for 1 hour.
9. **Support access (P2).** Ever support asks for access; the owner approves 24 hours of `viewer` on one project; it
   expires by itself; every staff action under it is audited with the grant id.

## 3. Decisions

### 3.1 The model

1. **Scopes nest:** `workspace ⊃ project ⊃ environment ⊃ resource`. A hosting check names the token and the object's
   scope `AccessScope { project, environment, resource, kind, labels, env_kind, env_name, env_protected }`.
   Workspace-level checks (teams, billing, SSO) are unchanged. A binding may also name a **target** (H03: a server,
   pool or cluster; scope kind `target`) for `compute:*` tokens: who may place resources on it (`use`), open a host
   terminal (`exec`) or manage it (`manage`). Invitations may carry bindings, applied on acceptance.
2. **Effective permissions at a scope** = the workspace role's grant ∪ every binding of the account, or of a group it
   belongs to, whose scope contains the object and whose condition matches. A principal's narrowing then applies: an API
   key's `scopes` ∩ its `restrict` (decision 15). **Additive only:** no deny rules; a smaller right comes from a smaller
   role. A key never exceeds its owner, evaluated per request.
3. **Base role `guest`** (new, the least): holds `teams:read` only, so a member can be limited to the projects their
   bindings name. Order `guest < viewer < member < admin < owner`; the four existing roles are unchanged (additive under
   D-H0; spec 001 has no project-scoped rights, so nothing it defines changes).
4. **Levels** (cumulative), mapped to permission tokens by verb:

   | Level | Grants (verbs) |
   |---|---|
   | `view` | `read`, except `SENSITIVE_READS` |
   | `view-sensitive` | + `SENSITIVE_READS` (`logs:read`, `audit:read`, `console:read` (H18), plus every token a plugin manifest lists in the new `sensitive_reads` field) |
   | `deploy` | + `deploy`, `run`, `approve` (deploys, rollbacks, restarts, promotes, job runs; approving where a rule names the holder) |
   | `write` | + `create`, `write`, `attach`, `use`, `exec` |
   | `delete` | + `delete` |
   | `admin` | + `manage`, `install` (bindings, rules and tokens **inside the scope**; never workspace roles) |

   Every hosting plugin names its tokens `<plugin>:<verb>`, where `<plugin>` is its id or a prefix it declares in
   its manifest (`token_prefixes: ["pools", "cloud"]` for `compute`, `["k8s"]` for `managed-k8s`, `["variables"]` for
   `secrets`, `["services"]` for `catalog`; unique across the installation, and a boot check refuses a duplicate or
   a prefix equal to another plugin's id; action ids follow the same rule), with these verbs (a boot check refuses an unknown verb
   from a plugin that declares `hosting_verbs: true`). A plugin whose rights are finer than these verbs declares each
   extra verb in its manifest with the level that grants it (`extra_verbs: { "files-read": "view-sensitive",
   "restore": "deploy", "console": "write", "host": "admin" }`, e.g. H18's `console:files-read`, H15's
   `backups:restore`, H31's `vms:console`, H18's `console:host`); an extra verb without a level is refused at boot.
5. **Presets** (built in, not editable): `viewer` = `view`; `developer` = `write` where `env.protected = false` and
   `view-sensitive` where it is true; `deployer` = `deploy` on every environment in scope (approvals still apply) +
   `view-sensitive`; `operator` = `write` everywhere in scope; `admin` = `admin` in scope. A binding names a preset, a
   level, or a workspace custom role (`one_roles`), whose token list is then granted only inside the scope.
6. **Conditions:** `{all: [{attr, op, values[]}]}`, `attr` ∈ `labels.<key>`, `project.labels.<key>`, `kind`,
   `env.kind`, `env.name`, `env.protected`; `op` ∈ `in`, `not_in`, `exists`; ≤ 8 clauses. Evaluated in memory for
   checks and compiled to SQL for lists (`labels @> …`, `= ANY(…)`).
7. **Labels** (`key=value`) on projects, environments and resources: `labels jsonb` added to
   `p_projects.projects`, `p_resources.environments`, `p_resources.resources` (expand migrations in those plugins);
   keys `^[a-z][a-z0-9_.-]{0,62}$`, values ≤ 63 characters, ≤ 32 per object; `ever.*` keys are system-set and
   read-only. The console shows labels as coloured tags (colour from a hash of the key).
8. **Groups:** `one_groups (id grp_…, workspace_id, name, description, sso_group)`, members with `source manual|sso`;
   flat (no nesting), ≤ 200 per workspace. `sso-oidc` configs gain `groups_claim` (default `groups`): at every SSO
   sign-in the member's `sso`-sourced memberships are replaced by the claim's values mapped through `sso_group`;
   manual memberships are untouched.
9. **Evaluation:** `TenancyAuthorizer::authorize_scoped` loads the role, the account's and its groups' bindings once
   per request (request-scoped, no cross-request cache), walks the scope chain and answers. `Authorizer` (core port)
   gains `authorize_scoped(principal, workspace, permission, &AccessScope)` with a **default implementation that
   calls `authorize`**, so other authorizers and existing call sites compile unchanged. `Access::require_scoped`
   wraps it. Lists call `visible(principal, workspace, permission) → ScopeFilter (All | Some { projects,
   environments, resources, conditions })`, applied in SQL by `ScopeFilter::sql_clause`. Budget: ≤ 1 ms p99 added
   per check with 5,000 bindings in a workspace (constitution V).
10. **Not found vs forbidden:** an object outside every scope where the principal holds a `read` token answers 404
    (the tenancy rule extended); inside a readable scope a missing token answers 403 naming the token and the scope.
11. **Builders (spec 013, spec 001 D18):** `roles::is_builder` takes the union of workspace grants and binding grants,
    so a `guest` with a `developer` binding is a builder; service accounts are never builders (they send no app
    heartbeat) and `builder_count` excludes them. Per-heartbeat billing is unchanged.
12. **Changes take effect at once:** binding, group and role changes are audited (`access.binding_created|deleted`,
    `access.group_member_added|removed`), emit `access.changed`, and the realtime layer re-authorises that
    workspace's subscriptions, ending those that lost read access within 1 s (the "removed member loses the stream at
    once" rule extended to scopes).

### 3.2 Service accounts and tokens

13. **Service accounts** are `one_accounts` rows with `kind = 'service'` (default `'person'`): no email, session or
    identity; one membership with base role `guest`; rights only from bindings; name `^[a-z][a-z0-9-]{1,40}$`; created
    and deleted by `access:manage` holders; deleting one revokes its tokens. The audit actor reads `service:<name>`.
14. **Deploy tokens** are API keys of a service account with `kind = 'deploy'`, printed `oned_<prefix>_<secret>`
    (personal keys stay `one_…`), stored as SHA-256 like every key; expiry default 365 days (max 730); warnings at 14,
    7 and 1 days (event `token.expiring`, H17); optional `allowed_cidrs`; optional `rate_limit_per_minute` (default
    600). Deploy tokens drive the API, CLI and MCP; H10's deploy hooks keep their own `odh_` credentials and HMAC
    signatures (H10 decision 7), so a hook can only deploy what its selector names.
15. **Personal keys** gain `restrict` (scopes the key may act in), `paused_at` (a paused key answers 401 `key_paused`),
    **roll** (a new secret; the old one stays valid for `overlap` 0–24 h, default 1 h), an optional
    `rate_limit_per_minute` and the same expiry warnings. Their default expiry stays "none" (Q-H23-2). Lowering a
    member's role shrinks their keys on the next request; removing the member revokes them.
16. **Keyless CI federation:** a service account may hold trust rules `{issuer, audience (default
    https://<api host>), claims {repository, ref, environment, workflow_ref, …: exact or glob}}`. Issuers on the
    allow-list: GitHub Actions (`https://token.actions.githubusercontent.com`), GitLab.com and self-managed GitLab
    URLs the admin adds. `POST /v1/teams/token-exchange` (RFC 8693 shape) verifies the JWT against the issuer's JWKS
    (fetched through `ever_one_outbound::public`, cached 1 h, `exp`/`nbf`/`aud` checked, ≤ 60 s skew), matches one
    rule, and mints a 15-minute key of that service account (`kind = 'federated'`), audited with the claims.
17. **CLI device grants and MCP OAuth** (exist) mint personal keys; their consent screens gain an optional project
    restriction (`restrict`).

### 3.3 Protected environments and approvals

18. **Plugin `approvals`** (schema `p_approvals`) is the provider of H10's **`DeployApprovals`** slot (H10 decision
    22: `requirement(ApprovalQuery) → { approvals, eligible, timeout }`; decisions on deployments are H10's rows in
    `p_deployments.approvals`, permission `deployments:approve`, distinct approvers, never the requester). This spec
    adds three optional fields to H10's answer (additive): `deny` (a problem that refuses the deployment outright),
    `recent_auth_minutes` and `wait_minutes`; H10's `approve` step honours them. A **rule** per environment:
    `deployers` (subjects; default: holders of `deploy` there), `required_approvals` (0–5), `approvers` (accounts and
    groups; service accounts never), `allowed_refs` (globs; a release from another ref → `deny`, e.g. `["main"]`),
    `require_checks` (H08 commit status names that must be green, else `deny`), `wait_minutes`
    (0–1440 after the last approval), `recent_auth_minutes` (the approver's session signed in or re-proved within N
    minutes; 0 = off), `freeze[]` (`{from, to, reason}`: blocks every trigger, manual ones too, unlike H10's deploy
    windows, which hold only automatic triggers), `timeout` (default H10's 72 h), `applies_to` ⊆ `deploy`,
    `promote`, `rollback`, `delete`, `rollout-wave` (H20), `bulk-delete` (H20), `restore` (H15),
    `rollback_without_approval` (default true: rolling back to a release that already ran there needs no approval).
    Deploy windows stay H10's (decision 11).
19. **Defaults change nothing:** a `protected` environment (H01: `production` by default) has **no** approval
    requirement until a rule exists (A-H01-1 and the rules of spec 001). The console offers presets: "1 approval", "2
    approvals, main only" (the rule for Ever's own global apps, applied to the staff workspace's production
    environments).
20. **Actions other than deployments** (H20 rollout waves and bulk deletes, H15 restores into a protected
    environment, environment and resource deletes) ask through a second slot this spec adds to
    `crates/contracts/deploy`, **`ActionApprovals`** (`require(ActionQuery { workspace, environment, action, subject,
    actor, plan_hash }) → Allow | Deny(problem) | Pending(request id)`), recorded in `p_approvals.requests` and
    `decisions` with the same rule fields; states `pending → approved | rejected | expired | void` (a different
    plan hash voids it). Events `approval.requested|approved|rejected|expired|voided` for both kinds (H17 notifies
    approvers); the waiting program resumes on `wake` (H02 decision 5).
21. **Override:** a holder of `admin` on the environment may override a pending approval or a freeze with a typed
    reason (≥ 20 characters); it is audited as `approval.overridden` and notifies every approver and workspace owner.

### 3.4 Audit

22. **`one_audit` gains** (expand migration, nullable): `project_id`, `environment_id`, `resource_id`, `source`
    (`console|api|cli|mcp|assistant|webhook|platform|system|schedule`), `request_id`, `client_net` (the client address
    truncated to /24 for IPv4 or /48 for IPv6; never the full address). The append-only trigger is unchanged.
    `ever_one_audit::Entry` gains `.scope(…)` and `.source(…)`; every hosting action fills them.
23. **Views:** `GET /v1/teams/{team}/audit` gains filters `actor`, `action` (prefix), `project`, `environment`,
    `resource`, `source`, `from`, `to`, cursor pagination (100 per page). `audit:read` workspace-wide sees everything
    (an `ADMIN_READS` token, unchanged); `view-sensitive` at a project sees that project's rows only. Live tail: topic
    `audit` (allow-listed fields, admins). Resource pages show an Activity tab (H25 places it).
24. **Exports:** `GET …/audit/export?format=jsonl|csv&…` streams any range (30 requests per hour; `audit.exported`
    audited). Scheduled exports `p_teams.audit_exports (destination: a `storage` contract target, credentials sealed;
    daily 02:00 UTC; `jsonl.zst`)` write `audit/<workspace>/<YYYY-MM-DD>.jsonl.zst` and `manifest.json` `{count,
    sha256, previous_manifest_sha256}`; the chain makes a deleted or edited day detectable. A failed export notifies
    admins. Rows in Postgres are never pruned (the table is append-only by trigger).

### 3.5 Staff and sign-in strength

25. **No impersonation.** Staff support access is a binding a workspace owner approves: `support.request` (staff with
    `admin:staff`, naming projects, level `viewer` or `operator`, reason, duration ≤ 72 h) → the owner approves in the
    console → a binding with `source: support` and `expires_at`; every staff action under it carries
    `support_grant_id` in the audit; the owner may revoke at any time; without a grant staff get 404 like anyone.
26. **Sign-in strength:** `recent_auth_minutes` works with the account's sign-in methods (email link, OIDC, team SSO)
    and accepts a passkey or TOTP step-up (decision 26a); whether a second factor is required is each workspace's choice
    (Q-H23-11). 26a. **Second factors.** Accounts may enrol passkeys (WebAuthn, verified with `coset` Apache-2.0 and
    RustCrypto `p256`/`ed25519-dalek` MIT/Apache-2.0; no MPL crate) and TOTP (RFC 6238, the staff TOTP code in `admin`
    reused), and get 10 single-use recovery codes (stored hashed). A workspace setting `require_second_factor` (owners;
    default off, Q-H23-11) makes members without a factor see only the enrolment page for that workspace; service
    accounts are exempt. `recent_auth_minutes` (decision 18) and host terminals (H18 `console:host`) accept a passkey or
    TOTP step-up. Enrolment, use and removal are audited (`account.factor_added|used|removed`).

### 3.6 Surfaces (constitution IX)

27. **Actions:** `access.bindings.list|create|delete`, `access.groups.list|create|update|delete|add_member|
    remove_member`, `access.service_accounts.list|create|delete`, `access.tokens.list|create|pause|resume|roll|revoke`,
    `access.federation.list|create|delete`, `access.check`, `account.api_keys.restrict|pause|resume|roll`,
    `labels.set` (projects, environments, resources), `approvals.rules.get|put|delete`, `approvals.requests.list|get|
    approve|reject|cancel|override`, `audit.list|export`, `audit.exports.list|create|delete|run`,
    `support.request|approve|revoke`. **REST:** `/v1/teams/{team}/bindings`, `/groups[/{id}/members]`,
    `/service-accounts[/{id}/tokens|/federation]`, `/access/check`, `/audit`, `/audit/export`, `/audit/exports`,
    `/support-grants`; `POST /v1/teams/token-exchange`; `/v1/account/api-keys/{id}:pause|:resume|:roll`;
    `/v1/approvals/rules/{environment}`, `/v1/approvals/requests[/{id}:approve|:reject|:cancel|:override]`.
    **CLI:** `ever-one access bind|unbind|check|groups …|service-accounts …|tokens …`, `ever-one approvals list|approve|
    reject|rules get|set`, `ever-one audit list|export`. **MCP** tools for each (`destructiveHint` on revoke, override,
    delete). **Console:** Team → Access (a matrix of members and groups × projects and environments), Groups, Service
    accounts and tokens, environment settings → Protection, an Approvals inbox (header badge), the Audit page.
28. **`access.check`** explains a decision ("allowed by binding `rb_…` (developer on project shop)" or "missing
    `deployments:deploy` on production; holders: …"); members may ask about themselves, `access:read` holders about
    anyone.
29. **New tokens:** `access:read` (in `ADMIN_READS`: it names other people), `access:manage`, `approvals:read`,
    `approvals:manage`, `audit:export`.

### 3.7 Further rules

30. **Presets for small setups** (H55 decision 54): `app-operator` grants `write` without the `exec` verb
    (an app's restarts, logs, updates, backups, restores and settings; no terminal); `app-user` grants `view` and the
    `use` verb (opening the app).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/core` | T0 | `AccessScope`; `Authorizer::authorize_scoped` default method |
| `crates/plugin-api` | T1 | manifest fields `sensitive_reads`, `hosting_verbs`, `extra_verbs` |
| `crates/tenancy` | T2 | `guest`, levels, presets, bindings, groups, conditions, `authorize_scoped`, `visible`, `is_builder` with bindings, support grants |
| `crates/auth` | T2 | `one_accounts.kind`; `one_api_keys.kind`, `restrict`, `paused_at`, `rolled_secret_hash`, `overlap_until`, `allowed_cidrs`, `rate_limit_per_minute`, `expiry_warned_at`; `oned_` prefix; federation rules |
| `crates/audit` | T2 | scope, source, request id, client network columns; filters; export stream |
| `crates/contracts/deploy` | T1 | `ActionApprovals` slot; optional `deny`, `recent_auth_minutes`, `wait_minutes` on H10's `DeployApprovals` answer |
| `crates/plugins/approvals` | T4 | new: rules, requests, gate, schedules, surfaces |
| `crates/plugins/{teams,account,sso-oidc,projects,resources}` | T4 | routes and pages of §3.6; `groups_claim`; `labels` columns |
| `crates/realtime` | T2 | re-authorise subscriptions on `access.changed` |
| `packages/plugins/{teams,approvals}` | — | Access matrix, Groups, Service accounts, Protection, Approvals inbox, Audit |

## 5. Acceptance criteria

- **A-H23-1** Every existing tenancy, teams, SSO and roles test passes unchanged (`escalation_and_key_limits_hold`,
  `base_roles_grant_by_verb`, the e2e-roles job).
- **A-H23-2** A property test compares `authorize_scoped` with an independent reference model over random roles,
  bindings, groups, conditions, keys and objects; scenario 1's preset × protected × action table is a fixed vector.
- **A-H23-3** Scoped lists, search, topics and MCP tools return only visible objects; outside → 404 (an admin seeing
  the planted object is the control).
- **A-H23-4** Keys: lowering the owner's role shrinks the key on the next request; a `restrict`ed key outside its
  scopes → 404/403; a paused key → 401 `key_paused`; a rolled key's old secret works until `overlap_until` only.
- **A-H23-5** Service accounts cannot sign in or hold a session; deploy tokens are `oned_`-prefixed; service accounts
  are never counted as builders (spec 013's billing tests extended; a `guest` with a `developer` binding is counted).
- **A-H23-6** Federation: a matching token mints a 15-minute key; a wrong repository or ref, an expired, forged or
  wrong-audience JWT is refused; a JWKS URL resolving to a private address is refused.
- **A-H23-7** Approvals: N approvals excluding the requester (H10's rows); an action approval is voided by a new plan
  hash; expiry at the rule's timeout; `allowed_refs` refuses a feature-branch release; a freeze blocks deploys and an override passes it with an audit
  row and notifications; `rollback_without_approval` passes a rollback (a fresh release as control).
- **A-H23-8** `recent_auth_minutes`: an approval from a session older than the limit is refused (a fresh session is
  the control).
- **A-H23-9** SSO groups: a changed claim updates `sso` memberships at sign-in and leaves `manual` ones untouched.
- **A-H23-10** Every hosting action's audit row carries the scope columns when its input names a project,
  environment or resource (a test enumerates the action registry).
- **A-H23-11** An export equals the rows it covers; the manifest chain verifies; deleting a day's object breaks it
  (control).
- **A-H23-12** Losing read access ends the affected subscriptions within 1 s.
- **A-H23-13** `authorize_scoped` adds ≤ 1 ms p99 with 5,000 bindings; scoped list endpoints stay within their budget
  on the seeded corpus.
- **A-H23-14** Support grants need the owner's approval, expire on time, and staff without one get 404.
- **A-H23-15** Every action of §3.6 is reachable on REST, CLI and MCP; `access.check` output matches goldens.
- **A-H23-16** Second factors (decision 26a): a passkey (WebAuthn test vectors and a software authenticator) and TOTP
  (RFC 6238 vectors) enrol and step up; a recovery code works once; with `require_second_factor` on, a member without
  a factor reaches only enrolment (a member with one, and a service account, are the controls).

## 6. Not in this spec

SAML, SCIM and LDAP (a later spec; groups are the target SCIM will fill); requiring second factors by default
(Q-H23-11; decision 26a builds them); session
idle timeouts; deny rules; Kubernetes RBAC from bindings (H28 maps groups); fork pull-request preview rules (H12); the
deploy-hook endpoint and trigger semantics (H10); abuse holds and reputation (existing `billing` holds, H30); console
sign-in IP allow-lists (later); shareable invitation links and per-connection (Git provider) bindings (later).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H23-1 | Deny rules | None; additive bindings only (simpler to audit and explain). |
| Q-H23-2 | Default key expiry | Personal keys none; deploy tokens 365 days; federated 15 minutes. |
| Q-H23-3 | MFA or passkeys for approvers | Not required here; `recent_auth_minutes` asks for a fresh sign-in with the account's own methods. |
| Q-H23-4 | Client address in the audit | Truncated network (/24, /48), never the full address. |
| Q-H23-5 | Audit retention | No pruning in Postgres; scheduled exports for archives. |
| Q-H23-6 | Nested groups | None: groups are flat. |
| Q-H23-7 | Approvals on protected environments by default | None until a rule exists; presets offered. |
| Q-H23-8 | A base role `guest` below `viewer` | Added (D-H0); the other four base roles are unchanged. |
| Q-H23-9 | Staff impersonation | Never; owner-approved, time-boxed support grants. |
| Q-H23-10 | CI federation issuers | GitHub Actions and GitLab (SaaS and self-managed URLs the admin adds). |
| Q-H23-11 | A second factor by default | Not required: passkeys, TOTP and recovery codes are available to everyone (decision 26a); each workspace owner may require them. |

## 8. Constitution check

I (bindings live in the tenancy core because one evaluator decides every surface; rules and approvals are a plugin; the
gate is a contract slot) ✓ · II (`jsonwebtoken` MIT for JWT verification; `coset` Apache-2.0 and RustCrypto for
passkeys; no MPL WebAuthn crate) ✓ · III (tokens as hashes; no lock-in: audit exports are plain JSONL) ✓ · IV (access
changes re-authorise streams; approvals live) ✓ · V (A-H23-13) ✓ · VI ✓ · VII (A-H23-1…15, reference-model property
test, controls; RBAC e2e mandatory) ✓ · VIII (no new service) ✓ · IX (§3.6; the assistant is checked as the person) ✓ ·
XII ✓ · XIII (D-H0; the four base roles unchanged, Q-H23-8) ✓.
