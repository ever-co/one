# Spec 009: The `EverAuthAdapter` for every `0`

**Parent:** [spec 001](../001-platform/spec.md) and [rules.md](../001-platform/rules.md): R21 and R109, and also R22 (GitHub
tokens sealed, least privilege, never logged), R23 (`0 login` device grant), R25 (permission tokens; a viewer is read-only),
R108 (the CLI's operational verbs against Ever One), D15 (GitHub App user-to-server tokens, OAuth App fallback) and D20 (the
console runs bare `0`, and the runner starts a separate `0 ui`).

**Framework side:** Zero 019, `packages/plugins/ui/src/auth/{contract,tokens,adapter}.ts` in `ever-co/zero`.

## 1. What this is

### 1.1 What `0` asks for

The dashboard depends on two operations, and nothing else. This is Zero's contract, verbatim (`packages/plugins/ui/src/auth/contract.ts`):

```ts
/** The current user, as resolved by whichever adapter is mounted. */
export interface CurrentUser {
  /** Stable identifier for the user from the adapter. */
  readonly id: string;
  /** e.g. GitHub login — matches members in team.yml when present. */
  readonly handle?: string;
  readonly displayName?: string;
}

/**
 * A GitHub access token used for Octokit operations (read/list repos, create the project's data
 * repo, etc.). This is a SECRET: it MUST be obtained through this adapter / a secrets provider and
 * MUST NEVER be written to any ever-workspace file.
 */
export type GitHubToken = string;

/** Distinct, surfaceable failure modes (so access problems are not generic load failures). */
export type AuthErrorReason =
  | 'unauthenticated' // no identity yet — `0 login` has not produced a usable identity/token
  | 'token-unavailable' // identity exists but no GitHub token is available
  | 'token-revoked' // the previously-granted token was revoked
  | 'forbidden'; // the token lacks scope for the requested operation

/** The shape an `AuthError` carries. */
export interface AuthErrorShape {
  readonly reason: AuthErrorReason;
  readonly message: string;
}

export interface EverAuthAdapter {
  getCurrentUser(): Promise<CurrentUser | null>;
  getGitHubToken(): Promise<GitHubToken>;
}
```

The kernel hands the dashboard a resolved provider of this shape (`packages/plugins/ui/src/auth/tokens.ts`):

```ts
export interface ResolvedAuthLike extends AuthProvider {
  getCurrentUser?(): Promise<CurrentUser | null> | CurrentUser | null;
  getGitHubToken?(): Promise<GitHubToken> | GitHubToken;
}
```

A consumer that authorizes by role needs a principal with the role in it, so `whoami` answers one as well:

```ts
export type BaseRole = 'owner' | 'admin' | 'member' | 'viewer';
export type Role = BaseRole | (string & {}); // base role OR a tenant-custom role name (resolved store)

/** Resolved, authenticated principal scoped to the ACTIVE team. */
export interface AuthedUser {
  userId: string; // the account id
  organizationId: string; // active team
  role: Role;
  githubLogin: string;
}
```

### 1.2 Who asks

| Caller | Where it runs | Credential it holds |
|---|---|---|
| `0` on a developer's machine | laptop, CI | The `0 login` device-grant API key (`one_<prefix>_<secret>`, 90 days, scoped to what its approver allowed). |
| `0 ui` on a developer's machine | loopback server inside the `0` process | The same key, used server-side. The browser never sees it. |
| `0` in a console session (D20) and the `0 ui` the runner starts beside it | runner job, `kind: console` | `EVER_AUTH_URL` + `EVER_AUTH_TOKEN` (per session, hashed in `p_console.sessions.identity_hash`). |
| `0` in a task (`0 build` render, `0 plugin …`) | runner job, `kind: task` / `rebake` | The same two variables, when a person started it (decision 24). |
| The hosted SPA | browser | The `one_session` cookie. `GET /v1/auth/me` answers who, but not in the framework's shape. |

### 1.3 What this spec covers

1. **A `ever-auth` plugin** with two endpoints: `GET /v1/ever-auth/whoami` (who, team, role, effective permissions, bound project) and `POST /v1/ever-auth/github-token` (the person's own GitHub user-to-server token, with its expiry; audited and rate-limited).
2. **Three credentials, one answer.** A device-login or personal API key, a per-job identity token (console, task, render), or a browser session (whoami only).
3. **Job identity for every runner job a person started.** Every console session, and every task and render a person started, carries `EVER_AUTH_URL` (the host) and `EVER_AUTH_TOKEN` (an `onej_…` token that works only on `/v1/ever-auth/*`, only while the job lives). These two names are reserved, so a project cannot replace them: a project that could redirect `EVER_AUTH_URL` would receive the next member's token. Platform work that only *runs as* someone (a watch re-bake as the project's creator) gets neither (decision 24).
4. **An explicit GitHub scope.** `0 login` can ask for `github:token`, which grants the permission `ever-auth:use`. The approver can untick it. No key gets the GitHub token without that explicit scope.
5. **Problem+json with the framework's reason.** Every error carries `reason`, one of Zero's `AuthErrorReason` values, so `0` can map it straight onto `AuthError`.

The device login itself (R23) is the `cli` plugin's: `POST /oauth/device/code` and `POST /oauth/token`, the paths Zero
hard-codes (spec 003 decision 10).

## 2. Decisions

1. **One plugin, two endpoints, three credentials.**
   - The plugin crate `crates/plugins/ever-auth` (id `ever-auth`, "Framework identity"), owns both endpoints. It has no tables. It reads identity through `ever-one-auth` and `ever-one-tenancy`, tokens through the VCS contract, and job identities through a registry in the runner contract (decision 9).
   - It is a plugin so that an operator can turn it off (cargo feature `plugin-ever-auth`, on by default). With it off, both routes 404. Zero reads that as "no identity" (`getCurrentUser()` answers `null`), and jobs get no `EVER_AUTH_*`.
   - **No separate role endpoint.** `whoami` carries `role` and the effective `permissions`. A `0 ui` that gates an action checks the permission locally (decision 7 has the mapping).
   - **One auth system per deployment (R21).** The adapter is a view over the platform's only identity: `ever-one-auth` sessions and keys, plus the tenancy roles. It mounts no second auth handler. Its paths do not touch `/api/auth`, the path a local Better Auth would use.

2. **Paths.** Zero hard-codes no adapter path, so the paths follow Ever One's plugin convention (`/v1/{plugin}/…`):

   | Method | Path | Contract operation |
   |---|---|---|
   | `GET` | `/v1/ever-auth/whoami` | `getCurrentUser()`, and R21's role |
   | `POST` | `/v1/ever-auth/github-token` | `getGitHubToken()` |

   - `GET /v1/console/identity` stays as a deprecated alias behind the console setting `legacy_identity` (decision 13), because a feature is gated, never removed.
   - The `0` side builds each URL as `${EVER_AUTH_URL}/v1/ever-auth/<op>`. `EVER_AUTH_URL` is the host's origin (decision 9) or the `0 login` host. `one-app.ever.co` and `one-api.ever.co` serve the same binary, so either host answers.
   - The `no_store` middleware (`crates/server/src/app.rs`, security T15) sets `Cache-Control: no-store` on every `/v1/` answer. The tests pin it for both routes.

3. **Credentials.** Every request carries exactly one credential.

   | Credential | How it arrives | Resolved by | `whoami` | `github-token` |
   |---|---|---|---|---|
   | API key: device login or personal key | `Authorization: Bearer one_<prefix>_<secret>` | `SessionResolver` → `Principal::ApiKey` | yes | only when the key's scopes **explicitly** list `ever-auth:use` (decision 7), and never a key an MCP client holds (decision 25) |
   | Job identity token: console, task, render | `Authorization: Bearer onej_<43 chars>` | `JobIdentities::resolve` (decision 9); valid on no other route | yes | a console session: yes, if the person's role grants `ever-auth:use`. A task or render: no, unless the operator sets `task_github_token` (decision 24) |
   | Browser session | `one_session` cookie | `SessionResolver` → `Principal::Account` | yes | **no**: 403 `forbidden`. A browser never holds a Git token, because the platform makes its own GitHub calls server-side. |
   | Anything else (no credential, unknown, expired, revoked; `Principal::Assistant`) | | | 401 `unauthenticated` | 401 `unauthenticated` |

   - **How a request resolves.** The global resolver turns `Bearer onej_…` into `Principal::Anonymous` cheaply: `api_keys::resolve` returns `None` at `strip_prefix("one_")`, with no database hit, and it never falls back to the cookie. The plugin then reads the header itself:
     - a `Bearer onej_…` header is resolved as a job;
     - otherwise the plugin uses `CurrentPrincipal`.
   - **Membership is re-checked on every call:**
     - keys and sessions: `TenancyAuthorizer::effective_permissions`, which also covers the SSO requirement (R24) and key liveness;
     - jobs: `TenancyAuthorizer::permissions_of`.

     `None` (no longer a member, or a key for another team) is 401 `unauthenticated`. A removed person has no identity in the team.
   - **CSRF.** CSRF applies only to `Principal::Account`. Bearer credentials need no header, and browser sessions are refused at `github-token` anyway.

4. **`GET /v1/ever-auth/whoami`.**
   - **Request:** no body. Optional query `project=<slug>` for keys and sessions. It needs `projects:read` and is resolved with `ProjectDirectory::resolve` in the credential's team. It is ignored for job tokens, which always answer their bound project.
   - **Response:** `200`, `application/json`. `user` is Zero's `CurrentUser` verbatim, and `authed` is the `AuthedUser` of §1.1 verbatim, so each consumer can pass its object through unchanged. The rest of the envelope is in Ever One's snake_case.

     ```ts
     /** GET /v1/ever-auth/whoami — 200 body. */
     export interface EverAuthWhoami {
       /** Zero 019 `CurrentUser`: what `getCurrentUser()` returns. */
       readonly user: CurrentUser;
       /** The `AuthedUser` of §1.1. `githubLogin` is null when GitHub is not connected. */
       readonly authed: { readonly userId: string; readonly organizationId: string; readonly role: Role; readonly githubLogin: string | null };
       /** The team the credential acts in (an API key's fixed team; a session's active team; a job's team). */
       readonly workspace: { readonly id: string; readonly slug: string; readonly name: string; readonly personal: boolean };
       /** The membership role: a base role or a custom role name (Ever One `crates/tenancy/src/roles.rs`). */
       readonly role: Role;
       /** Effective permission tokens, sorted: the role's grants, narrowed by an API key's scopes. */
       readonly permissions: readonly string[];
       /** The job's project, or the one `?project=` named; otherwise null. */
       readonly project: { readonly id: string; readonly slug: string; readonly provider: string; readonly owner: string; readonly repo: string; readonly branch: string } | null;
       /** What authenticated this call. Never a secret. */
       readonly credential: {
         readonly kind: 'api_key' | 'job' | 'session';
         /** The key id, job id (session/task id) or browser session id. */
         readonly id: string;
         readonly job_kind: 'console' | 'task' | 'rebake' | null;
         /** An API key's narrowing scopes (permission tokens); null otherwise. */
         readonly scopes: readonly string[] | null;
         /** RFC 3339: key expiry, or the job's hard stop (console `created_at + max_minutes`, task `created_at + max_minutes`); null for none. */
         readonly expires_at: string | null;
       };
       /** Whether `github-token` can be expected to work. No token, no network call. */
       readonly github: { readonly connected: boolean; readonly login: string | null };
     }
     ```

   - **Where each field comes from:**
     - `user.id` and `authed.userId`: the account ULID.
     - `user.handle` and `authed.githubLogin`: the GitHub login from the person's VCS connection (`VcsProvider::user_link`, network-free). The fallback is the `one_identities.username` for provider `github` (sign-in with GitHub). Otherwise the field is absent (`handle`) or null (`githubLogin`).
     - `user.displayName`: `Account.name` when it is not empty, otherwise absent. Email is never returned, so it cannot end up in a dashboard or a log line.
     - `authed.organizationId` and `workspace.id`: the team id.
     - `role` and `authed.role`: `workspaces::role_of`.
   - **Not audited.** A key's `last_used_at` already records use.

5. **`POST /v1/ever-auth/github-token`.**
   - **Request:** `Content-Type: application/json`. The body is optional; `{}` is the same as no body. `#[serde(deny_unknown_fields)]`:
     ```ts
     export interface EverAuthGitHubTokenRequest {
       /** Optional, for the audit trail only: `[a-z0-9-]{1,32}`, e.g. "ui", "console", "deploy". */
       readonly purpose?: string;
     }
     ```
   - **Response:** `200`, `application/json`, `Cache-Control: no-store`:
     ```ts
     /** POST /v1/ever-auth/github-token — 200 body. `token` is what `getGitHubToken()` returns. */
     export interface EverAuthGitHubToken {
       readonly token: GitHubToken;
       readonly token_type: 'bearer';
       readonly host: 'github';
       /** The GitHub login the token belongs to, when known. */
       readonly login: string | null;
       /** RFC 3339. Always set unless the operator allowed non-expiring tokens (decision 8). */
       readonly expires_at: string | null;
     }
     ```
   - **Order of work:**
     1. resolve the credential;
     2. check the permission (decision 7);
     3. rate limit (decision 10);
     4. call `VcsProvider::user_grant(account, min_valid)`. It may refresh the token, which is a network call, so it happens outside any transaction;
     5. open a transaction, record the audit entry, commit;
     6. answer.

     If the audit write fails, the answer is 500 `internal` and no token is returned: it fails closed.

6. **Errors are RFC 9457 problem+json with a `reason` member.**
   - `ApiError` has an optional extension member, `reason`, rendered next to `type`, `title`, `status` and `detail` (RFC 9457 §3.2). The `type` stays the platform's generic kind. `reason` carries Zero's `AuthErrorReason` wherever one applies.
   - **Example:**

     ```json
     { "type": "urn:ever-one:conflict", "title": "Conflict", "status": 409,
       "detail": "Connect GitHub to let 0 act on your behalf.", "reason": "token-unavailable" }
     ```

   - **Cases:**

     | Situation | Status | `type` | `reason` |
     |---|---|---|---|
     | No credential; unknown, expired or revoked key; ended or unknown job; person no longer a member | 401 | `urn:ever-one:unauthenticated` | `unauthenticated` |
     | Browser session asks for the token | 403 | `urn:ever-one:forbidden` | `forbidden` |
     | Key without an explicit `ever-auth:use` scope; role without `ever-auth:use`; team requires SSO the session did not use; `?project=` without `projects:read` | 403 | `urn:ever-one:forbidden` | `forbidden` |
     | `?project=` names no project in this team | 404 | `urn:ever-one:not-found` | — |
     | GitHub not connected; connection expired with no refresh token; a non-expiring token the operator has not allowed (decision 8) | 409 | `urn:ever-one:conflict` | `token-unavailable` |
     | GitHub refused the stored refresh token, or the sealed token no longer opens (`vcs-github` maps both to `OneError::Forbidden("reconnect GitHub …")`) | 409 | `urn:ever-one:conflict` | `token-revoked` |
     | No `VcsProvider` registered under the configured `github_provider` (`vcs-github` dormant) | 503 | `urn:ever-one:not-configured` | `token-unavailable` |
     | GitHub unreachable during a refresh | 502 | `urn:ever-one:upstream` | `token-unavailable` |
     | Rate limited | 429 | `urn:ever-one:too-many-requests` | — (and `Retry-After: <seconds>`) |
     | Audit write failed (no token is returned) | 500 | `urn:ever-one:internal` | — |

     The last row uses `ApiError::internal()`, which has a generic detail; the cause goes to the log.
   - **The `detail` texts tell the person what to do next:**
     - "Run `0 login` again and allow GitHub access."
     - "Connect GitHub in Settings → Account → Git."
     - "Ask an admin for the `ever-auth:use` permission."

     They never echo a token, key or header.

7. **Scopes, permissions and roles.**
   - **The permission token** is `ever-auth:use`, declared in the `ever-auth` manifest. Base roles grant by verb (`crates/tenancy/src/roles.rs`), so `use` lands in member, admin and owner, and not in viewer. Custom roles may add it.
   - **Viewers.** A viewer is read-only (R25), so the platform does not broker a write-capable credential for them. They can still get their own token from GitHub (`0 login --host github.com`).
   - **The device-login scope** is `github:token` → `["ever-auth:use"]` in `crates/plugins/cli` `permissions_of`. The full table, with what each base role can use:

     | `0 login` scope | Permissions on the key | viewer | member | admin | owner |
     |---|---|---|---|---|---|
     | `project:read` (default) | `projects:read`, `deployments:read`, `logs:read`, `domains:read`, `secrets:read`, `compute:read`, `tasks:read` | ✓ | ✓ | ✓ | ✓ |
     | `project:deploy` | `deployments:create`, `deployments:write`, `domains:write`, `secrets:write` | — | ✓ | ✓ | ✓ |
     | `project:secrets` | `secrets:manage` | — | — | ✓ | ✓ |
     | **`github:token`** | **`ever-auth:use`** | — | ✓ | ✓ | ✓ |

     A key never exceeds the role: `authorize` checks the role first and the key's scopes second.
   - **Explicit-only rule.** `github-token` requires `ever-auth:use` *in the key's own scopes*. An unscoped personal key (empty scopes means the member's full permissions) does **not** get the token. This keeps `vcs-github`'s standing rule (`browser_only`: "an API key can neither read the person's private repo list nor connect or disconnect GitHub, whatever its scopes") for every key that did not opt in.
     - A device-login key whose approver did not grant it gets 403 and the detail "Run `0 login` again and allow GitHub access."
     - A person who wants the token in CI creates a personal key with the `ever-auth:use` scope (`POST /v1/account/api-keys {scopes: ["ever-auth:use", …]}`). The scope list there offers every held permission.
   - **The approver can narrow.** `POST /v1/cli/device` takes `scopes?: string[]`, a subset of the requested scopes. Approving with a subset stores the subset, and anything else is 400. The device page shows each requested scope as a ticked checkbox:
     - `github:token` reads "Act on GitHub as you: let `0` and `0 ui` get your own GitHub token from Ever. Each request is logged."
     - It is disabled, with a note, when the approver's role lacks `ever-auth:use`, and the server refuses to store it then too (decision 27).
   - **What `0 ui` needs, per action.** For Zero's `AuthorizationPort` and UI gating, from `whoami.permissions`:

     | `0 ui` / `0` action | Permission in Ever One |
     |---|---|
     | Read views (projects, deployments, logs, domains) | `projects:read`, `deployments:read`, `logs:read`, `domains:read` |
     | Create or import a project, write a registry entry | `projects:create`, `projects:write` |
     | Deploy; promote, roll back, cancel | `deployments:create`; `deployments:write` |
     | Secret values (`0 env pull --resolve`) | `secrets:manage` |
     | Console watch / type / open | `console:read` / `console:write` / `console:create` (spec 007 decision 7) |
     | Anything through Octokit as the person | `ever-auth:use`, to obtain the token |
     | Who am I, which team, which role | membership only |

   - `BaseRole` is the set of Ever One's `BASE_ROLES`, and a custom role is a flat list of permission tokens, so `role` passes through unchanged.

8. **What `getGitHubToken` returns: the person's own token, short-lived, audited.**
   - **Whose.** Always the person's GitHub *user-to-server* token from `vcs-github` (D15), sealed at rest with AAD `vcs-github:access:<account>`:
     - the person is the session's account, the key's owner, or the job's creator (`created_by`);
     - it is **never** an installation token (`watch_token`), and never another member's token;
     - commits made with it are the person's own (R7).
   - **Ceiling.** For the GitHub App (the D15 default), the token is limited to the intersection of the App's permissions, the person's access, and the repositories where the App is installed. That is the least-privilege ceiling R22 asks for.
   - **Short-lived.**
     - GitHub App user tokens expire after 8 hours. The operator must keep the App's "Expire user authorization tokens" setting on.
     - The adapter asks `vcs-github` for a token valid for at least `min_token_minutes` (default 15). It refreshes when less remains, and returns the real `expires_at`.
     - The OAuth App fallback, or an App with expiry turned off, issues tokens that never expire (`expires_at` NULL). **These are refused** with 409 `token-unavailable` unless the operator sets `allow_non_expiring_tokens: true`. When allowed, they are returned with `expires_at: null`.
   - **The VCS contract's methods** (`crates/contracts/vcs`), with defaults for a host that has nothing to add, such as `vcs-gitlab`:
     ```rust
     /// The person's own token and what is known about it. `Debug` never prints the token.
     pub struct UserGrant { pub token: String, pub login: Option<String>, pub expires_at: Option<OffsetDateTime> }

     /// The person's token, valid for at least `min_valid`, refreshed if needed; `None` when not connected.
     async fn user_grant(&self, account: AccountId, min_valid: time::Duration) -> Result<Option<UserGrant>, OneError> {
         Ok(self.user_token(account).await?.map(|token| UserGrant { token, login: None, expires_at: None }))
     }
     /// The connection as stored (no network, no unsealing): login, expiry, whether a refresh token can renew it.
     async fn user_link(&self, _account: AccountId) -> Result<Option<UserLink>, OneError> { Ok(None) }
     ```
     `vcs-github` implements both. `user_token(a)` is `user_grant(a, 5 min).map(|g| g.token)`. Decision 28 says what `user_link` reports.
   - **Refreshes are serialized per account.** Several `0` processes may refresh at once. GitHub rotates refresh tokens, so without serialization a second concurrent refresh would fail with `bad_refresh_token` and force a reconnect. So:
     1. `vcs-github` takes `pg_advisory_xact_lock(hashtextextended('vcs-github:refresh:' || account, 0))` in a transaction;
     2. it re-reads the row;
     3. it refreshes only if the token is still stale, and stores the new one in the same transaction.

     Within one process (decision 29), callers first take turns on an in-memory lock per account and the later ones find the first one's token, so only a refresh holds a database connection across the GitHub calls, at most four at once per process; the advisory lock waits at most 5 s (`lock_timeout`) for another replica.
   - **Audited.** Every 200 writes one `one_audit` entry in a transaction that commits before the answer:
     - action `ever-auth.github_token_issued`, in the team, target `account:<id>`;
     - data `{ via: "api_key" | "console" | "task" | "rebake", credential: <key id | job id>, purpose, host: "github", login, expires_at }`;
     - **never the token**.
     - Actor for keys: the real `Principal::ApiKey`.
     - Actor for jobs: `Principal::Account { account, session: SessionId::new() }` with `data.via`, the precedent the device-login audit already uses (`crates/plugins/cli/src/lib.rs`, `token`). Core has no `Principal::Job` variant.
     - Volume is bounded by decision 10. With a client that caches for 5 minutes (§4) it is at most about 12 per hour per `0` process.
   - **Test seam.** `github_provider` (default `"github"`) names the `VcsProvider` behind the operation. The e2e config sets it to `"fake"`.

9. **Job identity: environment, injection, reservation.**
   - **Variables the program receives.** They are constants in `crates/contracts/runner`, next to `agent_env`. Unlike `ONE_RUNNER_*`, the runner agent passes them to the program:

     | Variable | Value | Who sets it |
     |---|---|---|
     | `EVER_AUTH_URL` | The Ever host's origin, e.g. `https://one-app.ever.co`, with no path. It comes from the `ever-auth` setting `job_url`, defaulting to `ONE_PUBLIC_URL`. `job_url` is https, or http only on a loopback host (decision 26). | console, tasks |
     | `EVER_AUTH_TOKEN` | `onej_` + 256 random bits (URL-safe base64, 43 characters) | console, tasks |

     ```rust
     /// The variables the program itself receives (they reach `0`; `agent_env` never does).
     pub mod program_env {
         /// The Ever host `0` asks who it runs as: an origin such as `https://one-app.ever.co`.
         pub const AUTH_URL: &str = "EVER_AUTH_URL";
         /// The job's identity token (`onej_…`): valid only on `/v1/ever-auth/*`, only while the job lives.
         pub const AUTH_TOKEN: &str = "EVER_AUTH_TOKEN";
         /// Names the platform reserves in every program environment.
         pub const RESERVED_PREFIX: &str = "EVER_AUTH_";
     }
     ```

   - **Token storage.** Tokens stay with the plugin that owns the job, stored as their SHA-256 (`ever_one_auth::tokens::hash` of the full `onej_…` string), as every runner token is:
     - console: `p_console.sessions.identity_hash`;
     - tasks: `p_tasks.tasks.identity_hash`, with a partial index.
   - **Resolution goes through a registry** in `crates/contracts/runner`, like `VcsProviders`:
     ```rust
     pub struct JobIdentity {
         pub kind: &'static str,          // "console" | "task" | "rebake"
         pub job_ref: String,             // session id / task id
         pub workspace: WorkspaceId,
         pub account: AccountId,          // who the job runs as
         pub project_id: Option<String>,
         pub expires_at: Option<OffsetDateTime>, // the job's hard stop
     }
     #[async_trait]
     pub trait JobIdentityResolver: Send + Sync {
         /// Who a *live* job runs as, by the hash of its identity token; `None` when unknown or ended.
         async fn resolve(&self, token_hash: &str) -> Result<Option<JobIdentity>, OneError>;
     }
     /// Registered in `crates/server/src/app.rs` resources; console and tasks register resolvers in `init`;
     /// `ever-auth` sets the job URL in `init` (absent ⇒ jobs get no EVER_AUTH_*).
     #[derive(Clone, Default)]
     pub struct JobIdentities { /* Arc<RwLock<Vec<Arc<dyn JobIdentityResolver>>>>, Arc<RwLock<Option<String>>> */ }
     impl JobIdentities {
         pub fn register(&self, r: Arc<dyn JobIdentityResolver>);
         pub fn set_auth_url(&self, url: String);
         pub fn auth_url(&self) -> Option<String>;
         /// `None` unless `raw` starts with `onej_`; otherwise asks each resolver with `hash(raw)`.
         pub async fn resolve(&self, raw: &str, hash: impl Fn(&str) -> String) -> Result<Option<JobIdentity>, OneError>;
     }
     ```
   - **Liveness is in the query**, so nothing has to be revoked:
     - console: `SELECT workspace_id, project_id, created_by, created_at FROM p_console.sessions WHERE identity_hash = $1 AND state <> 'ended'`, with `expires_at = created_at + max_minutes`;
     - tasks and renders: `… FROM p_tasks.tasks WHERE identity_hash = $1 AND state IN ('starting', 'running') AND created_by IS NOT NULL`.

     An ended session, a finished, failed or reaped task, or a removed member answers 401.
   - **Who gets a token:**
     - every console session;
     - every task and render with an `actor` (`TaskSpec.actor`) that the actor started (`TaskSpec.started_by_actor`, decision 24).

     A task without an actor (a system job) gets neither variable: `0` then sees "no identity", which is the truth. So does platform work that only runs as someone: a watch re-bake (as the project's creator) and the census after a member's `0 add`.
   - **Injection order.** The two variables are written **last**, after `pass_env` and after the variables `ever.yml` declares, and any earlier `EVER_AUTH_*` is first removed:
     - console `create()`: `env.retain(|k, _| !k.starts_with(program_env::RESERVED_PREFIX))`, then insert;
     - tasks `start()`: drop `ONE_RUNNER_*` and `EVER_AUTH_*`, then insert.
   - **Reservation at the source.** `valid_secret_name` (`crates/contracts/secrets`) refuses `EVER_AUTH_*`, so no secret can be created under those names, and `declared_secrets` skips them. The operator's `pass_env` cannot replace them either.
   - **Runner agent:** it strips only `ONE_RUNNER_*` from the program's environment (`the_program_never_sees_agent_variables`), so `EVER_AUTH_*` reaches `0`, and also the `0 ui` the runner starts per D20, which shares the job's environment. A unit test pins that.
   - **Scope of a job token:** it opens only `/v1/ever-auth/*`. `0`'s hosted verbs from inside a session (`0 deploy` in a console) are not covered. They would need a job-scoped API key.

10. **Rate limits.** Fixed windows in Postgres (`ever_one_auth::rate::hit`, `one_rate_limits`), keyed by credential, never by IP: an address is only as good as the proxy in front ([security.md](../007-hardening/security.md) T7).

    | Endpoint | Bucket | Default limit |
    |---|---|---|
    | `whoami` | `ever-auth:whoami:<cred>` | 120 per minute |
    | `github-token` | `ever-auth:token:<cred>` | 30 per minute |
    | `github-token` | `ever-auth:token-account:<account>` (all credentials together) | 300 per hour |

    - `<cred>` is `key:<id>`, `job:<kind>:<ref>` or `session:<id>`.
    - An over-limit request gets 429 with `Retry-After`, the seconds left in the window.
    - The limits are settings: `whoami_per_minute`, `token_per_minute`, `token_per_hour_per_account`. Failed attempts count too.

11. **Security.**
    - **Scoping:**
      - a job token works on two routes, only while its job lives, only as the job's creator, and only in that team;
      - a key's team is fixed, its scopes narrow it, and the token needs an explicit opt-in;
      - a browser session can never fetch the token;
      - the role is re-read on every call, so a demotion or removal takes effect at once.
    - **Hashing at rest:**
      - job tokens: SHA-256 of the full token;
      - API keys: prefix plus SHA-256;
      - device codes: hashed.

      Lookups go by hash, so no plaintext comparison happens.
    - **The GitHub token itself:**
      - it stays sealed in `p_vcs_github.connections` (AES-256-GCM, AAD per account and kind);
      - the adapter keeps no copy, not even a cache;
      - it is not in the audit entry, any outbox event, any log line or any URL;
      - it travels only in the 200 body, over TLS, with `no-store`.
    - **No secrets in logs:**
      - the handler holds the token in `SecretValue`, whose `Debug` is redacted, and calls `expose()` only to serialize the answer;
      - no handler logs headers or bodies;
      - `TraceLayer::new_for_http()` records the URI but no headers, and no token ever goes in a path or query;
      - defence in depth: `tower_http::sensitive_headers::SetSensitiveRequestHeadersLayer` covers `authorization` and `cookie` in `crates/server/src/app.rs`.
    - **Exfiltration by redirect** is closed by decision 9: reserved names, written last.
    - **Where the token goes.** It never reaches the program's environment: the program *asks* for it through `/v1/ever-auth/github-token`, audited, and it is never pushed into `env`.
    - **Personal data:** whoami returns no email, and only the GitHub login and display name.
    - **On the client (§4):**
      - the token is sent only over https, except to a loopback host;
      - it is held only in memory;
      - it is never written to `ever.yml`, a workspace file or a log.

12. **Out of scope.**
    - Personalization claims (R90–R94; spec 005 §3). Their session boundary is `whoami`.
    - A GitLab twin of `getGitHubToken`: the contract is GitHub-only, and `vcs-gitlab` keeps its default `user_grant`.
    - Hosted verbs with a job token.
    - A `Principal::Job` variant in core.

13. **`GET /v1/console/identity` is deprecated and gated** (a feature is gated, never removed). The console setting `legacy_identity` (default `true`) keeps the route; `false` removes it. Its answers carry `Deprecation: true` and `Link: </v1/ever-auth/whoami>; rel="successor-version"`. It reads the same `p_console.sessions.identity_hash`, so `onej_…` tokens work on it. With `ever-auth` in the build, `EVER_AUTH_URL` is the adapter's origin; without it (and with `legacy_identity` on) the console points `EVER_AUTH_URL` at this endpoint. Either way the two variables are written last and `EVER_AUTH_*` from `pass_env` is dropped first. Its e2e test is `console_sessions_tell_their_program_who_it_runs_as`. With `ever-auth` in the build, the alias answers `git: null` and no email (the token goes only through the audited, rate-limited, `ever-auth:use`-checked route; nothing finds the alias through `EVER_AUTH_URL`), and it applies the `max_minutes` hard stop of decision 14. Only a build without `ever-auth` answers with a `git` member, unaudited.
14. **The console resolver checks the hard stop in the query** (`created_at > now() - max_minutes`), not only `state <> 'ended'`, so a session past `max_minutes` stops answering before the minutely reaper ends it.
15. **A job token elsewhere is refused exactly as a signed-out request is.** On `GET /v1/projects` that is the platform's anonymous answer (403 `sign in required`), not 401; the e2e test pins "same as signed out" rather than a status.
16. **An approver cannot approve an empty subset** (400): a key with no scopes is an unscoped key, which would widen, not narrow, the request. The narrowing `UPDATE` is guarded with `scopes @> $5`. `GET /v1/cli/device` answers `scope_permissions` (what each requested scope grants), so the page shows what unticking removes. A scope the approver's role cannot grant (`github:token` without `ever-auth:use`) is shown unticked and disabled, with why.
17. **`credential.expires_at` is null for browser sessions.**
18. **A host answer that makes no sense (`OneError::Invalid`) during a refresh maps to 502 `token-unavailable`**, like an unreachable host; the 409 `token-revoked` stays for `Forbidden` (the host refused the stored credential).
19. **The concurrent-refresh test is an e2e test** (`refreshes_are_serialized_per_account` in `crates/server/src/e2e.rs`), because it needs the assembled `vcs-github` plugin with its sealer, which the e2e harness has. It runs two `user_grant`s against a stub GitHub that rotates refresh tokens: one refresh, both get the same token.
20. **`vcs-fake`'s `user_token` follows the `/grant` knob too** (it delegates to `user_grant`), so a fake `absent` person has no clone token either. Accounts nobody set get the default answer.
21. **`/v1/auth/me` reports an API key's key-narrowed permissions** (`effective_permissions`), and a browser session's role permissions.
22. **`ever-auth` has an `openapi()` fragment** (the two routes and their failure statuses), and declares `env: &[]`, `storage: &[]` under R14: it reads its settings from config and the public URL from the platform's resources.
23. **`ApiError.reason`** is a public field like the others, `None` where no reason applies.
24. **Attribution is not identity.** A job runs *as* someone for the clone, the push-back and the attribution; it gets *their* identity only if they started it. `TaskSpec.started_by_actor` (and `DeployRequest.started_by_actor`, set from the principal, never from the `created_by` fallback) says so: a watch re-bake runs the pushed commit's code as the project's creator, and the census after a member's change runs as the creator too, so neither gets `EVER_AUTH_*`. Independently, `github-token` answers a task or render job only when the operator sets `task_github_token: true` (default false): a task runs repository code nobody is watching (a committed `node_modules/ever-plugin-*` is imported by `0 build`), and nothing a render or `0 plugin …` does needs the person's GitHub token. A console session, the one job the person sits in, keeps it. Tests: `job_identities_answer_only_while_the_job_lives` (a platform re-bake has no identity; the console token gets the token, audited as `via: console`; task and render tokens get 403), `hosting_builds_serves_and_rolls_back_a_site` (the watch's render had no identity, Alice's deploy had).
25. **No MCP client gets the token.** The MCP OAuth flow drops `ever-auth:*` from what a client may ask for (server and consent page), never re-issues it from an older grant (and never widens a grant that would be left empty), and `github-token` refuses any key named `MCP: …` (`ever_one_auth::api_keys::MCP_NAME_PREFIX`, the name every MCP key gets), whatever its scopes. The token goes to the person's own `0`, nowhere else.
26. **`job_url` is https, or http on loopback only** (`127.0.0.1`, `localhost`, `[::1]`), matching §4's transport rule: the job token, and the GitHub token it fetches, cross it. An in-cluster plain-http service URL is refused at `configure`; a plain-http public URL off loopback is logged as a warning.
27. **The server holds the device page's line.** An approver whose role lacks `ever-auth:use` cannot store `github:token`: an explicit choice of it is 400, and an approval that sends no `scopes` stores the requested scopes the role can grant. The page re-seeds its choice when the approver switches team, and never sends a scope the active role cannot grant.
28. **`whoami.github.connected` is what `github-token` would conclude, from storage:** `VcsProvider::user_link` reports the login, the expiry and whether a refresh token can renew it, so an expired connection with nothing to renew it, or a never-expiring token the operator does not allow, reads `connected: false` (the login is still reported).
29. **A slow GitHub cannot drain the pool** (with decision 8). Waiting for a refresh holds no database connection; at most four refreshes per process hold one across their GitHub calls; a caller that cannot get its turn within 30 s, or whose advisory lock waits past 5 s, gets the host-unavailable error (502 `token-unavailable` at `github-token`).
30. **The OpenAPI fragment lists every failure status** of both routes, with a `EverAuthProblem` schema whose `reason` is an enum of the four `AuthErrorReason` values. The console's environment layering is a pure function (`layer_env`) with its own unit test for an operator's `pass_env` under the reserved names.

## 3. Acceptance

- **R21.** `whoami` answers the person, team, role and effective permissions to API keys, job tokens and browser sessions. `github-token` answers keys and jobs, with typed reasons. There is one auth system.
- **R109.** Every console session, and every task and render a person started, carries `EVER_AUTH_URL` + `EVER_AUTH_TOKEN`, and every `0` on a laptop can use its `0 login` key.
- **e2e tests** in `crates/server/src/e2e.rs`, against Postgres, with `"ever-auth": { "github_provider": "fake" }`:
  - `ever_auth_adapter_answers_whoami_token_and_role`
    - Device login with `project:read github:token` → the key's `whoami` has `user.id` = the account, `role` "owner", `authed.organizationId` = the team, and `permissions` contains `ever-auth:use` and not `deployments:create`.
    - `github-token` → 200 with the fake host's user token (`fake:<account>`, never an installation token) and an `expires_at` about 8 h ahead. Both answers carry `Cache-Control: no-store`.
    - One `ever-auth.github_token_issued` audit row exists, and its JSON does not contain the token.
  - `the_github_token_needs_an_explicit_scope_and_never_reaches_a_browser`
    - A `project:read`-only device key, an unscoped personal key and a viewer's key each get 403 `reason: forbidden`.
    - A personal key scoped `ever-auth:use` gets 200.
    - A browser session gets 200 from `whoami` and 403 from `github-token`.
  - `job_identities_answer_only_while_the_job_lives` (beside `console_sessions_tell_their_program_who_it_runs_as`, decision 13)
    - A console session and an attributed task each answer `whoami` with `credential.kind: job` and the bound project.
    - A system task (no actor) has no `EVER_AUTH_TOKEN` in its `JobSpec.env`.
    - After the session ends or the task finishes → 401. After the person is removed from the team → 401.
    - The same token on `GET /v1/projects` → refused as a signed-out request is (decision 15).
  - `a_project_cannot_redirect_its_programs_identity`
    - Creating a secret named `EVER_AUTH_URL` is refused.
    - A `ever.yml` declaring `EVER_AUTH_URL: "secret:x"` and a task spec carrying `EVER_AUTH_TOKEN` both end with the platform's values in `JobSpec.env`.
  - `github_token_failures_carry_the_framework_reason`
    - Through the fake's knob `POST /v1/vcs-fake/grant {account, state, expires_in}`: `absent` → 409 `token-unavailable`, `revoked` → 409 `token-revoked`, `non-expiring` → 409 `token-unavailable`, then 200 with `allow_non_expiring_tokens`.
    - No provider → 503 `token-unavailable`.
    - Every error body is `application/problem+json`.
  - `ever_auth_requests_are_rate_limited_per_credential`: the 31st token request in a minute gets 429 with `Retry-After`, and another credential of the same person still gets 200.
  - `device_login_approver_can_drop_scopes`: approving with `scopes: ["project:read"]` gives a key without `ever-auth:use`, and a non-subset gets 400.
- **Unit tests:**
  - `crates/plugins/cli`: `codes_and_scopes`: `requested_scopes(Some("project:read github:token"))`, and `permissions_of("github:token") == ["ever-auth:use"]`.
  - `crates/http-api/src/error.rs`: `problem_json_carries_the_framework_reason`.
  - `crates/contracts/secrets`: `platform_names_are_reserved` (`EVER_AUTH_URL`, `EVER_AUTH_TOKEN`).
  - `crates/auth/src/tokens.rs`: `job_tokens_are_prefixed_and_never_parse_as_api_keys`.
  - `crates/contracts/runner`: `job_identities_route_only_onej_tokens`.
  - `crates/plugins/ever-auth`: `each_failure_maps_to_its_reason` (the decision 6 table) and `the_token_answer_debug_is_redacted`.
  - `crates/plugins/vcs-github`: `user_grant_reports_expiry_and_login`.
  - `crates/runner-agent`: `the_program_keeps_its_identity_variables`.
  - The concurrent-refresh lock is covered by `refreshes_are_serialized_per_account`, an e2e test in `crates/server/src/e2e.rs` (decision 19) with two concurrent `user_grant` calls against a stub token endpoint: one refresh, both succeed.
- `residency_guard` passes ([residency.txt](../001-platform/residency.txt) lists `p_tasks.tasks.identity_hash`).
- The device page passes the page-level axe check, with a fixture that has the `github:token` checkbox.

## 4. What a client does

This is the contract a `0` (or any other program) keeps when it uses the two endpoints as its `EverAuthAdapter`.

- **Which host and credential**, in this order:
  1. `EVER_AUTH_URL` and `EVER_AUTH_TOKEN` both set (a runner, CI);
  2. a stored `0 login` key for the configured host;
  3. nothing: no identity, and the dashboard runs read-only.
- **`getCurrentUser()`:** `GET ${base}/v1/ever-auth/whoami` with `authorization: Bearer <token>` and `accept: application/json`.
  - 200 → `body.user`.
  - 401 or 404 → `null`: prompt, don't hard-block.
  - 403 → `AuthError('forbidden', detail)`.
  - Anything else → `AuthError('unauthenticated', …)`.
- **`getGitHubToken()`:** `POST ${base}/v1/ever-auth/github-token` with body `{"purpose":"ui"}`.
  - 200 → `body.token`.
  - Otherwise → `AuthError(reason, problem.detail)`, where `reason` is `problem.reason` when it is one of the four `AuthErrorReason` values, else by status: 401 is `unauthenticated`, 403 is `forbidden`, and every other status (404 from a host without the adapter, 409, 429, 5xx, anything unexpected) is `token-unavailable`. A reason is never left undefined.
- **Cache:** memory only, until `min(expires_at − 5 min, now + 5 min)`. Never on disk, never logged.
- **Transport:** refuse a non-https base URL unless the host is `127.0.0.1`, `localhost` or `[::1]`.
- **The `0 login` key** goes in the operating system's credential store, with its host. The client reads the granted `scope` from the token answer, which the approver may have narrowed. A key without `github:token` gets the 403 `detail`: "Run `0 login` again and allow GitHub access."
