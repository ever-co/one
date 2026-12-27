# Security: controls, tenant isolation and threats

**Parent:** [spec 007](spec.md).
**Checked against:** [spec 001 NFR-005](../001-platform/spec.md), the [constitution](../../.specify/memory/constitution.md),
[rules.md](../001-platform/rules.md) (R4, R13, R14, R22–R25, R53, R56, R57, R73, R74, R79–R81, R91, R133, R140, R143), and OWASP
ASVS 4.0.3 Level 2.

## 1. How to read this file

§2 maps every NFR-005 control, and §3 every applicable ASVS L2 chapter, to the code that implements it and to the test that
proves it. §4 goes through tenant isolation surface by surface. §5 lists the threats that shaped the design and how the system
answers each one. §6 lists the controls that span plugins, and the residual risks with the reason each is accepted.

"Proof" names a test that asserts the behaviour, in `crates/server/src/e2e.rs` (and `crates/server/src/e2e/`) or in a crate's
own test module.

**Severity**, used in the [threat model](threat-model.md) as well:

- **High:** in a deployment built the documented way, a member of one team could reach another team's data or the platform's own secrets, or someone could take over an account.
- **Medium:** the same harm, but it needs a misconfiguration, a person who has already been removed, or a second weakness.
- **Low:** defence in depth, small information leaks, or abuse that is hard to reach.

## 2. NFR-005 controls

| Control | Implementation | Proof | Limits |
|---|---|---|---|
| Tokens stored only as hashes | Every bearer credential is 256 random bits from the OS RNG (`crates/auth/src/tokens.rs`), stored as SHA-256 hex (`tokens.rs`) and looked up by that hash. This covers: sessions (`crates/auth/src/sessions.rs`); sign-in links (`crates/auth/src/login.rs`); API keys, by prefix plus hash (`crates/auth/src/api_keys.rs`); invitations (`crates/tenancy/src/invitations.rs`); CLI device codes (`crates/plugins/cli/migrations/20261021180000_device_codes.sql`); and console, task, BYO-server and log-ingest tokens (the `token_hash` columns in those plugins' migrations). Comparisons made outside SQL use `tokens::constant_time_eq` (`tokens.rs`). The OAuth `state` and PKCE verifier are kept in plain text for their 10-minute, single-use life (`crates/auth/src/oauth_state.rs`). That is expected, because the verifier has to be sent to the provider. | `tokens_are_long_unique_and_url_safe`, `hashes_are_stable_hex`, `constant_time_eq_is_equality`; `account_sessions_and_deletion` (a revoked session gets 401); `cli_device_login_issues_a_scoped_single_use_key`. `secrets_rest_only_as_hashes_or_ciphertext` searches every column of every base table, whatever its type (each row as text, so arrays, `citext`, `char(n)`, enums and JSON are covered, and each needle as hex too, for `bytea`), after a real flow. It looks for a session token, an API key (whole, without `one_`, and its random part alone), a sign-in link token, an invitation token, a secret's value, a CLI device code and a webhook signing secret, and finds none. `job_and_connection_tokens_rest_only_as_hashes_or_ciphertext` runs the same search for the tokens that work runs with and the connections people make. Each token is searched for whole and without its prefix. Each is minted through the flow that issues it, and most are used once. It covers MCP authorization codes (one waiting, one exchanged), MCP access tokens and refresh tokens (spent and current). It covers a console session's runner (relay) token, its `EVER_AUTH_TOKEN` and its OTLP token, and a task's callback token and `EVER_AUTH_TOKEN`. Both come from a runner that keeps the environment it is given, and again as queued for a BYO server's agent (sealed in `p_compute.server_jobs`, AAD `compute:job:<id>`). It covers a BYO server's token (first and rotated), a cloud server's enrolment token and the token it enrols for, and a connected cloud's API token. It covers the GitHub and GitLab access and refresh tokens that a stand-in host grants on connecting and on a refresh; each connection is also read back and holds exactly those tokens, sealed for its row. It covers a log ingest token. The search runs before anything replaces the row a token was written to (an MCP refresh, a BYO token's rotation, a Git host's refresh). It runs again at the end, after the durable consumers have run. The final search does not run the queued jobs first, because the queue is shared with every other test and their due jobs would run against this test's stand-in hosts. Signing in already runs due jobs once while the stand-ins are configured, so this only avoids a further run. A waiting job is searched as it waits. It finds none. Queued mail is sealed (`Message::sealed_job`, AAD `mail.send`). Only the development mail capture (`p_mail.captured`) keeps links, by design. | None. |
| HttpOnly cookies and CSRF | **Session cookie.** `one_session` is `HttpOnly; SameSite=Lax; Path=/`, and also `Secure` when `ONE_PUBLIC_URL` is https (`crates/auth/src/cookies.rs`). It is set at `crates/plugins/auth/src/lib.rs`. **CSRF.** Double-submit: a cookie-authenticated request with any method other than GET, HEAD or OPTIONS must echo `one_csrf` in `x-one-csrf`. The two are compared in constant time (`crates/server/src/app.rs`). Bearer keys are exempt. There is no CORS layer, so a cross-origin page cannot send that header. **Other protections.** OAuth and the GitHub and GitLab connect flows are bound to the browser that started them by an HttpOnly `one_flow` cookie (`cookies.rs`, `crates/plugins/auth/src/lib.rs`). A sign-in link is previewed before it is consumed (`login.rs`). Post-sign-in redirects must be relative paths (`login.rs`). WebSocket upgrades check `Origin` (`crates/plugins/console/src/lib.rs`, `crates/plugins/collaboration/src/lib.rs`). | `sign_in_teams_invitations_roles_keys_and_csrf` (a write without the header gets 403; a Bearer key needs no header); `escalation_and_key_limits_hold` (a link is previewed, not consumed); `presence_shows_members_and_cursors` (a foreign `Origin` is refused); `only_our_origin_may_open_a_browser_socket`; `only_relative_paths_survive`. `security_headers_and_cookie_attributes` signs in over https and asserts the attributes: `one_session` is HttpOnly, Secure, `SameSite=Lax`, `Path=/`, host-only and lasting; `one_csrf` is the same but readable; sign-out clears both. | None. |
| Webhook signatures verified | **GitHub:** HMAC-SHA256 of the raw body (`X-Hub-Signature-256`) through `ring::hmac::verify`, de-duplication by `X-GitHub-Delivery`, and 400 when the signature does not verify (`crates/plugins/vcs-github/src/lib.rs`, `crates/crypto/src/lib.rs`). **GitLab:** a secret per watch, stored hashed and compared in constant time; an unknown watch and a wrong secret both get 401 (`crates/plugins/vcs-gitlab/src/lib.rs`). **Stripe:** the `t=`/`v1=` scheme with a 300 s tolerance, accepting any of several `v1` values (`crates/plugins/payments-stripe/src/webhook.rs`). Billing de-duplicates by event id and re-reads the subscription rather than trusting the payload (`crates/plugins/billing/src/lib.rs`). **Outgoing:** Standard Webhooks signatures, with a sealed secret per endpoint (`crates/plugins/webhooks/src/sign.rs`). | `github_webhook_paths_verify_and_dedupe`, `gitlab_repos_import_watch_and_push`, `signatures_verify_rotate_and_expire`, `deliveries_route_to_hints`, `webhook_signatures_verify_in_both_spellings`, `signatures_match_the_standard_webhooks_reference`, `webhooks_are_signed_filtered_retried_and_logged`. `a_signed_stripe_webhook_is_verified` sends signed events through `/api/webhooks/stripe`: a good signature is received, and a missing signature, another secret, a changed body and an old timestamp each get 400. | None. |
| Secrets sealed at rest | **Sealer.** `Sealer` uses AES-256-GCM (ring) with a random 96-bit nonce and a `kid`-versioned key ring. AAD binds each value to its row (`crates/crypto/src/lib.rs`). **Key requirement.** `ONE_SEAL_KEYS` is required unless the public URL is loopback (`crates/server/src/app.rs`). **secrets-ever.** Envelope encryption with a fresh data key per value; both seals are bound to `workspace/scope/environment/name` (`crates/plugins/secrets-ever/src/lib.rs`). **Also sealed:** queued mail (`mail.send` jobs carry sign-in and invitation links; the AAD is the fixed `mail.send`; a sent message keeps only its tag, and the core's upkeep (`crates/server/src/housekeeping.rs`, every 15 minutes in each worker) strips delivered mail and any parked mail in plain text), VCS tokens, webhook secrets, staff TOTP secrets (`crates/plugins/admin/migrations/20261023200000_admin.sql`), cloud tokens and BYO job env (`crates/plugins/compute/migrations/20261023100000_servers.sql`). **Reads.** No API returns a value, except the audited export, which needs `secrets:manage`. | `sealed_values_open_only_with_the_same_aad`, `rotated_keys_still_open_old_values`, `short_keys_are_refused`, `envelopes_are_bound_to_their_address`, `values_are_sealed_for_the_repository_key`, `path_segments_cannot_escape`; `operational_surfaces_secrets_domains_deployments_logs` (values are never listed; the export works). | `ever-one reseal` re-seals data under a new key, so an old key can be retired (item 20). Loopback mode falls back to an ephemeral key (T3). |
| GitHub user tokens encrypted | Access and refresh tokens are sealed with AAD bound to the account and to the kind of token (`crates/plugins/vcs-github/src/lib.rs`). The token never reaches `.git/config` or the program's environment: the runner gives it to git only, as `http.extraHeader` (`crates/runner-agent/src/lib.rs`). GitLab does the same (`crates/plugins/vcs-gitlab/src/lib.rs`). The connect flow uses PKCE, state and the browser-bound cookie, and accepts browser sessions only. The program is never handed the token in its environment; `0` may *ask* for the person's own token through `POST /v1/ever-auth/github-token` (spec 009): only with a console session's job token (a task's or render's only if the operator sets `task_github_token`; platform work that merely runs as someone gets no job token at all) or an API key scoped `ever-auth:use` (never one an MCP client holds), never from a browser, rate-limited per credential, audited (`ever-auth.github_token_issued`, without the token) before it answers, `no-store`, and refreshed under a per-account lock so concurrent refreshes cannot force a reconnect (waiters hold no database connection; at most four refreshes per process do). The deprecated `GET /v1/console/identity` (console `legacy_identity`) withholds the token whenever `ever-auth` is in the build; only a build without `ever-auth` answers it, unaudited, with a `git` member (spec 009 decision 13). | `sealed_values_open_only_with_the_same_aad`; `gitlab_repos_import_watch_and_push` works with a sealed token; `the_github_token_needs_an_explicit_scope_and_never_reaches_a_browser`, `ever_auth_adapter_answers_whoami_token_and_role`, `refreshes_are_serialized_per_account`, `job_identities_answer_only_while_the_job_lives`, `console_sessions_tell_their_program_who_it_runs_as`. `job_and_connection_tokens_rest_only_as_hashes_or_ciphertext` shows that the connections hold ciphertext. | None. |
| Auth endpoints rate-limited | Fixed-window counters live in Postgres (`crates/auth/src/rate.rs`). The limits: **sign-in link**, 5 an hour per address and 30 an hour per IP (`crates/plugins/auth/src/lib.rs`); **OAuth start**, 60 an hour per IP (the same file); **staff TOTP**, 5 misses lock step-up for 15 minutes (`crates/plugins/admin/src/lib.rs`); **device codes**, per caller and per network (S2), and polling answered with `slow_down` (`crates/plugins/cli/src/lib.rs`). | `sign_in_links_are_rate_limited_per_address`; `search_contact_flags_analytics_and_staff_step_up` (a wrong code, then a reused code); `staff_step_up_locks_after_five_wrong_codes`; `device_codes_are_limited_per_caller_and_per_network`. | The client IP comes from a forwarding header only when the peer is a trusted proxy (`ONE_TRUSTED_PROXIES`), which must be the only way in (T7). |
| CSP and security headers | One layer covers every response, including the SPA (`crates/server/src/security.rs`). **CSP:** `default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'; object-src 'none'`. **Other headers:** `nosniff`, `Referrer-Policy: strict-origin-when-cross-origin`, `X-Frame-Options: DENY`, HSTS for one year including subdomains, `Permissions-Policy`, and COOP `same-origin`. The headers are set with `if_not_present`, so a handler can override them. | `security_headers_and_cookie_attributes` pins all seven, with their values, on an API answer, a refusal, an unknown path and the SPA shell. | `style-src 'unsafe-inline'` and `img-src https:` are wider than the app needs. |
| Audit of privileged and assistant actions | `ever_one_audit::record` writes in the caller's transaction (`crates/audit/src/lib.rs`). The actor is the whole `Principal`, so the assistant is recorded as itself, on the person's behalf. These changes are recorded in the same transaction as the change: roles, members, invitations, API keys, SSO, secrets and their export, webhook endpoints, billing, and staff credit and holds (`crates/plugins/billing/src/staff.rs`). MCP records every call as `mcp.tool_called` (`crates/plugins/mcp/src/lib.rs`). Staff requests are audited (`crates/plugins/admin/src/lib.rs`). | `the_assistant_acts_through_actions_as_the_person` (the actor contains "assistant"); `sign_in_teams_invitations_roles_keys_and_csrf` ("the audit log saw all of it"); `audit_entries_commit_with_their_change_and_list_newest_first` (`crates/integration-tests/tests/core.rs`); `staff_grant_credit_and_hold_a_team`. | With one database role (`ONE_DB_ROLES=off`) that role owns the audit table, so only the trigger protects it (T6). The assistant's read-only tool calls are kept in the conversation but not in `one_audit`. |

## 3. OWASP ASVS 4.0.3, Level 2

All fourteen chapters apply. Requirement numbers are given where a specific one is met or only partly met.

### V1 Architecture, design and threat modelling

- **Meets:**
  - One evaluator answers every permission question, on every surface: `TenancyAuthorizer` (`crates/tenancy/src/lib.rs`).
  - It denies by default: a non-member gets 404, and a member without the permission gets 403.
  - The action layer authorises before an action's body runs (`crates/plugin-api/src/actions.rs`).
  - Crate tiers are enforced in CI (`tools/check-crate-tiers.mjs`).
  - Events reach browsers only through a field allow-list (`crates/realtime/src/public.rs`).
  - The [threat model](threat-model.md) is written down (1.1.2).
- **Limits:**
  - The least-privilege manifest (constitution I, R14): `outbound_hosts`, `env` and `storage` are enforced (an HTTP client limited to the declared hosts, an environment accessor and a store limited to the declared names and prefixes; a test reads every plugin's code for reads around them). The database is enforced too, behind `ONE_DB_ROLES` (item 21, spec 010): with `isolated` each plugin's `PgPool` is its own login, which reaches its own schema, the base grants and the core groups it declares (`Plugin::core_access`, listed by `ever-one plugins`), and the shared resources hold no pool at all; with `split` one runtime login holds every plugin's grants but owns nothing, so it has no DDL, no `TRUNCATE` and cannot disable a trigger. With the default, `off`, one login does everything. `Resources::require` still hands any other resource, the `Sealer` included, to any plugin, and `capabilities` are not checked at runtime. All plugins are first-party and compiled in, so these are limits of the design, not exploits; code in the process can still read the environment and memory, which roles do not contain.

### V2 Authentication

- **Meets:**
  - There are no passwords. Sign-in is by email link or by OAuth/OIDC with PKCE and state.
  - The link is 256-bit, lasts 15 minutes, is single-use, and is previewed before it is consumed.
  - Requesting a link gets the same 202 whether or not the account exists, so accounts cannot be enumerated (`crates/plugins/auth/src/lib.rs`).
  - A provider email links to an existing account only when the provider states that it is verified (`crates/plugins/auth/src/lib.rs`). An address the provider only implies is verified, such as Facebook's, signs no one in and starts no account (S3).
  - Requests for links and OAuth starts are rate-limited (2.2.1).
  - Staff use RFC 6238 TOTP: ±1 step, each code works once, and five misses lock step-up (2.8.x). Tests: `matches_rfc_6238`, `a_neighbouring_step_is_accepted_and_garbage_is_not`.
- **Limits:**
  - ASVS L2 lines up with NIST AAL2, which is multi-factor. An ordinary account has one factor by default: the mailbox or the identity provider. A person can add passkeys or TOTP, and a team can require a second factor (spec 044) or SSO, which brings the provider's MFA.
  - Email is not an approved out-of-band authenticator in NIST 800-63B §5.1.3.1. Email-link sign-in is a deliberate product choice and an accepted deviation (item 22).

### V3 Session management

- **Meets:**
  - A fresh 256-bit token is issued at sign-in (3.2.1, 3.2.2), stored hashed, and carried in an `HttpOnly`, `SameSite=Lax`, `Secure` cookie (3.4.1–3.4.3, 3.4.5).
  - Sign-out and revocation take effect at once (3.3.1). People can list and revoke their other sessions (3.3.4).
  - Deleting an account revokes every session and key (`crates/auth/src/accounts.rs`).
  - Enrolling TOTP needs a sign-in within the last ten minutes (3.7.1, staff only).
- **Limits:**
  - Sessions last 30 days, with no idle timeout (`crates/auth/src/sessions.rs`). L2 asks for 12 hours, or 30 minutes idle (3.3.2).
  - The cookies have no `__Host-` prefix (3.4.4).
  - The CSRF token is not tied to the session. That is acceptable for double-submit when there is no CORS.
  - API keys never expire unless the person asks (T11).

### V4 Access control

- **Meets:**
  - Access is enforced on the server in every handler, through `Access::require` and `Access::require_in` (`crates/tenancy/src/access.rs`) (4.1.1, 4.1.3).
  - It fails closed: an unknown topic, an unknown action or an unknown runner is refused (4.1.5).
  - Object-level checks bind `workspace_id` in each query (4.2.1). See §4.
  - CSRF (4.2.2).
  - Staff need TOTP step-up, and a non-staff caller gets 404 (4.3.1). Test: `search_contact_flags_analytics_and_staff_step_up`.
  - Custom roles can never grant owner-only tokens, and nobody can change their own role. Test: `escalation_and_key_limits_hold`.
- **Limits:**
  - The GitHub App installation that reads a watch is chosen by repository, not by team. A watch therefore exists only after a person's own access was checked (T2, T9).

### V5 Validation, sanitisation and encoding

- **Meets:**
  - Inputs are typed serde structs, and many use `deny_unknown_fields`.
  - Slugs, emails, secret names and environments are checked against strict patterns (`crates/contracts/secrets/src/lib.rs`).
  - Redirects are restricted to relative paths (5.1.5).
  - SQL is parameterised. Every `AssertSqlSafe(format!(…))` interpolates a column-list constant only (5.3.4).
  - Commands run as argv vectors, and plugin names are checked before they are used (`crates/plugins/integrations/src/lib.rs`) (5.3.8).
  - The SPA has no `innerHTML` sink; Solid escapes text.
  - HTML email escapes user values (`crates/plugins/teams/src/mail.rs`) (5.3.3).
  - Deployment URLs must be http(s) (`crates/plugins/deployments/src/lib.rs`), and surface links must be internal, http(s) or mailto (spec 003 §18).
  - Outgoing webhooks connect only to the address that was checked, so DNS rebinding does not reach a private one (5.2.6, T5).
  - Action input is validated against the action's declared JSON Schema (T16).

### V6 Stored cryptography

- **Meets:**
  - The algorithms are vetted, from `ring`: AES-256-GCM, HMAC-SHA256 and RS256 (6.2.1–6.2.5).
  - Randomness comes from the OS CSPRNG (6.3.1).
  - Keys carry a version. AAD binds each sealed value to its address.
  - Off loopback, the server refuses to start without `ONE_SEAL_KEYS`.
  - Rotating keys: `ever-one reseal --to <kid>` re-seals under the current key, so an old key can be retired (6.4.1, item 20).
  - The hosting sites' tokens are sealed (T8).
- **Limits:**
  - The key ring lives in the server's environment, not in a KMS. Anything that runs as the same Unix user can read it (6.4.2, T1).

### V7 Error handling and logging

- **Meets:**
  - Errors are RFC 9457 problem+json. Internal and upstream causes go to the log, never to the client (`crates/http-api/src/error.rs`; test `an_internal_error_never_leaks_its_cause`) (7.4.1).
  - Logs are `tracing` JSON.
  - The audit row is written in the same transaction as the change.
  - Sign-ins, failed sign-ins and 403s are logged as security events (7.2.1, 7.2.2; item 23).
- **Limits:**
  - In `ONE_DB_ROLES=off` (the default) the application role owns the audit table, so it could disable the append-only trigger (7.3.3, T6). With `split` or `isolated` no runtime login owns it (item 21), and `the_runtime_cannot_rewrite_history_or_change_the_schema` proves the trigger cannot be disabled or dropped and the table cannot be truncated.
  - Some tokens travel in URLs (`?t=` for a site's framework views), where they can end up in access logs (T8).

### V8 Data protection

- **Meets:**
  - No API returns a secret value, apart from the audited export.
  - Log bodies are kept only under R79.
  - Analytics are pseudonymous (R91).
  - The residency guard checks every table and column against an allow-list (R143). Test: `residency_guard_matches_the_allow_list`.
  - Login links, OAuth states and rate-limit windows are pruned on a schedule.
  - Responses that can carry a secret are sent with `Cache-Control: no-store` (8.2.1, T15).

### V9 Communication

- **Meets:**
  - TLS ends at the edge (the ingress or the proxy in front of it). HSTS is sent on every response.
  - Outbound HTTP uses rustls with webpki roots; OpenSSL is banned in `deny.toml` (9.2.1).
  - Webhook endpoints must be https.
  - Session cookies are `Secure` when the public URL is https.
- **Note:** TLS to Postgres depends on `sslmode` in `DATABASE_URL`, which is not enforced in code (9.2.2): the operator sets it (item 18).

### V10 Malicious code

- **Meets:**
  - Builds use `Cargo.lock` with `--locked`.
  - `cargo deny` gates licences, bans, sources (unknown registries and git sources are denied) and RustSec advisories (10.3.2, 14.2.1). npm advisories are gated too.
  - CI installs pnpm packages with `--frozen-lockfile`.
  - `clippy` runs with `-D warnings`, and `unwrap_used` is denied.
  - The image installs with `--frozen-lockfile` and pins the framework CLI's version. GitHub Actions are pinned to commit SHAs (T14).

### V11 Business logic

- **Meets:**
  - Money is integer minor units. The ledger is append-only, balanced and idempotent.
  - Usage is de-duplicated by id. The spend cap alerts at 75 % and pauses at the cap.
  - Staff credit grants are capped at $10,000 and idempotent.
  - Abuse holds stop new work but never stop reads or exports.
  - Caps exist for consoles per team, presence sockets, webhook endpoints, contact submissions (5 an hour), analytics (burst and daily) and MCP batches (50) (11.1.2, 11.1.4).
  - Tests: `billing_runs_hobby_upgrade_cap_resume_top_up_and_cancel`, `staff_grant_credit_and_hold_a_team`, `the_cap_alerts_at_75_and_pauses_at_the_limit`.

### V12 Files and resources

- **Meets:**
  - Avatars are capped at 2 MiB (`crates/plugins/account/src/lib.rs`), and their type is sniffed from the bytes, never trusted from the request.
  - Artifact uploads have a size limit and at most two are held in memory (12.1.1, 12.2.1).
  - Storage keys cannot escape their root (`objects_round_trip_and_keys_cannot_escape`) (12.3.1).
  - Stored files are served with `nosniff`.
  - Server-side requests to a URL a person gives go through the guarded client (12.6.1, T5).

### V13 API and web services

- **Meets:**
  - The API is one REST surface with an OpenAPI document generated from the handlers.
  - axum's `Json` extractor requires a JSON content type (13.2.5).
  - CSRF protects cookie-authenticated calls (13.2.3).
  - Webhook payloads are verified before they are parsed (13.2.6).
  - MCP is stateless, has a batch limit, and returns refusals as results.
  - Action, MCP and assistant tool arguments are validated against their schema (13.2.2, T16).

### V14 Configuration

- **Meets:**
  - The security headers are listed under NFR-005.
  - There is no CORS layer, so the API is same-origin only (14.5.3).
  - The image runs as uid 10001.
  - The fake providers are opt-in: `vcs-fake`, `model-fake`, `deploy-fake`, `dns-fake`, `payments-fake`, `oidc-fake` and `hosting-local`. `oidc-fake` also refuses to start unless the public URL is a loopback address (spec 011 D16).
  - Development mode on a network address needs an explicit `ONE_DEV=1` (14.3.2, T3), and `runner-local` is opt-in off loopback (14.2.2, T1).
- **Limits:** `/v1/plugins` is public: it lists the installed plugins, without their variable names and storage (14.3.3, T13).

## 4. Tenant isolation

**The core rule.** Every surface ends in `TenancyAuthorizer::authorize` (`crates/tenancy/src/lib.rs`), and it decides in this order:

1. No account → 403.
2. An API key, or a team's SSO session, used for another workspace → 404.
3. Not a member → 404.
4. The team requires a sign-in method (an installation-wide provider, or `sso:<config>` for its own identity provider) that this session neither signed in with nor holds an unexpired proof of → 403 `sso-required`; a key issued under another method → 403 (spec 011).
5. The role lacks the permission → 403.
6. An API key's scopes narrow what is left.

`active_workspace` (`lib.rs`) re-joins the membership on every call, so a session whose active workspace is stale falls back to the person's own. `effective_permissions` (`lib.rs`) applies the same rules for surfaces that filter rather than ask, and it also re-checks whether a key is still alive.

| Surface | How workspace scoping is enforced | Code | Tests | Limits |
|---|---|---|---|---|
| HTTP | Handlers call `Access::require` for the active workspace, or `require_in` for a workspace named in the path (the `teams` routes use `team_id` → `require`). They bind `workspace_id` in every object query, for example `tasks` show (`WHERE id = $1 AND workspace_id = $2`) and every endpoint query in `webhooks`. Another workspace's object answers 404. Org-wide lists are one workspace-scoped query (R74). | `crates/tenancy/src/access.rs`; `crates/plugins/teams/src/lib.rs`; `crates/plugins/tasks/src/lib.rs`; `crates/plugins/webhooks/src/lib.rs` | `sign_in_teams_invitations_roles_keys_and_csrf` (a non-member gets 404); `projects_registry_watch_and_permissions` (R70: another team gets 404); `search_contact_flags_analytics_and_staff_step_up` ("no leak across teams"; SSO refuses search); `escalation_and_key_limits_hold` | This is per-handler discipline. There is no row-level security, and no test fails when a new handler forgets `workspace_id`. |
| SSE topics (`/rt/sse`) | **Matching.** The longest matching prefix rule applies. A topic that no rule matches is refused, and one refused topic refuses the whole request. At most 32 topics. **Workspace rules** parse the workspace id from the topic and call `authorize` with the rule's permission. **OwnAccount rules** compare the account id. **Public.** Only `hello:` is public. **Payloads.** Event data crosses only through the per-type field allow-list. | `crates/server/src/realtime.rs`; `crates/realtime/src/public.rs` | `sign_in_teams_invitations_roles_keys_and_csrf` (a non-member cannot subscribe to the team topic); `only_allow_listed_fields_cross`, `an_unclassified_type_crosses_empty`, `topics_are_isolated` | The check happens at connect and again when access changes (T4). Streams are capped per process: 32 for an account's browser sessions, 4 per API key and 16 for all of an account's keys (kept apart from the browser's), 32 per address and 256 in all when signed out (S1). |
| Presence (`/rt/presence`) | **Admission.** The `Origin` check, then the active workspace, then `effective_permissions`, which applies membership, SSO, and the key's liveness and scopes. **Rooms.** The room key is `"{workspace}:{room}"`, so no room spans two teams, and `valid_room` rejects `..`. **Limits.** Caps per account, team and room answer 429. **Re-check.** The socket re-checks every 60 s. | `crates/plugins/collaboration/src/lib.rs` | `presence_shows_members_and_cursors` (a stranger is alone in their own room; a forged `Origin` and `../x` are refused); `rooms_cursors_and_colours`; `cursor_frames_are_throttled_and_a_flood_closes` | None found. |
| MCP (`/mcp`) | **Who.** `SignedIn` accepts an API key or a session; a session's POSTs pass CSRF. **Where.** The workspace is the key's own, or the session's active one. **What.** `tools/list` offers the actions that `permissions_of` allows, narrowed by the key's scopes. `tools/call` → `invoke` → `authorize` in that workspace. **Audit.** Every call is audited. | `crates/plugins/mcp/src/lib.rs`; `crates/plugin-api/src/actions.rs` | `the_assistant_acts_through_actions_as_the_person` (MCP section: same tools, same refusals); `every_action_is_reachable_on_every_surface` | None found. |
| Assistant | **Who.** Browser sessions only; an API key's scopes could not be honoured. **Binding.** A conversation is bound to (account, workspace) when it is created. Every later call re-checks `assistant:use` in that workspace with the person's own session, so SSO applies. **Tools.** The tools offered are the actions the account may perform in that workspace. A call to a tool that was not offered is refused, and the rest go through `invoke` as `Principal::Assistant`. **Confirmation.** Destructive actions wait for the person to confirm. **Prompt.** The system prompt treats text from tools, repos, logs and webhooks as data. | `crates/plugins/assistant/src/lib.rs` | `the_assistant_acts_through_actions_as_the_person` (acts as the person and is audited as the assistant; destructive actions wait; a viewer is refused; a member is never offered admin tools) | `check_sso` skips `Principal::Assistant`, so a turn already running when a team turns SSO on finishes; the next message is refused. Negligible. |
| API keys | **Binding.** A key is bound to one workspace when it is issued. The resolver turns it into `Principal::ApiKey { workspace }`. `authorize` answers 404 for any other workspace and narrows by scopes. **Issuing.** Needs a browser session and `keys:create`, and the scopes must be a subset of the issuer's. **Refusals.** The assistant, key management and VCS connect all refuse keys. **CLI keys** are narrowed to the scope's permissions and last 90 days. | `crates/auth/src/resolver.rs`; `crates/tenancy/src/lib.rs`; `crates/plugins/account/src/lib.rs`; `crates/plugins/cli/src/lib.rs` | `escalation_and_key_limits_hold` (no assistant, no key management, own workspace only); `sign_in_teams_invitations_roles_keys_and_csrf` (a key is refused outside its scope); `cli_device_login_issues_a_scoped_single_use_key` | A team's sign-in requirement applies to keys: a key issued before it, or outside it, is refused (spec 011 D9). An unscoped key follows its owner's role as that role changes. Personal keys have no default expiry (T11). |
| Webhooks | **GitHub in.** One App secret. A push becomes `vcs.push` with no workspace. `projects` then matches active watches by host, owner, repo and ref (`crates/plugins/projects/src/watch.rs`). A watch exists only for a repo that a person could read when they created or imported the project (`crates/plugins/projects/src/ops.rs`). Unmatched pushes are audited (R53). **GitLab in.** One hook and secret per team, with the watch id in the URL. `Push.workspace` is set, so only that team's projects react. **Payments in.** Customer → workspace mapping happens at the provider, and billing re-reads the subscription (R36). **Outgoing.** Endpoint rows carry `workspace_id`. Fan-out takes the workspace from the event topic (`webhooks/src/lib.rs`) and sends catalogue fields only. Each secret is sealed with AAD `webhooks:<endpoint>`. | as cited | `github_webhook_paths_verify_and_dedupe`; `gitlab_repos_import_watch_and_push` ("the other team's watch is untouched"); `payloads_carry_only_catalogue_fields`; `webhooks_are_signed_filtered_retried_and_logged` | GitHub watch reads use the App installation chosen by repo alone (`crates/plugins/vcs-github/src/lib.rs`). Every watch has passed a person-access check, and the check is repeated (T2, T9). |
| Consoles | The session row carries its workspace. A browser socket needs `console:read`, plus `console:write` (and the billing gate) to type. The runner socket needs the session's own token. | `crates/plugins/console/src/lib.rs` | `console_runs_a_program_and_streams_it`; `read_only_viewers_cannot_type` | None found. Access is re-checked while a socket is open (T4), and no workload runs on the API host off loopback (T1). |

## 5. Threats and how the system answers them

### T1 (High): a member's work running on the API host

A runner that starts processes beside the server would share its user, filesystem and network, and so could read the server's
environment (`DATABASE_URL`, `ONE_SEAL_KEYS`).

- `runner-local` is opt-in off loopback, and `PUT /v1/compute` refuses `local` where it is not offered.
- Consoles, builds and tasks run on a runner of their own: a Kubernetes Job, a container, or a server the team connected. A build of a person's repository is assumed to run arbitrary code.
- **Residual:** the other runners have no operator allow-list. An installation offers the runners it is built and configured with.

### T2 (High): making the platform read a repository its team cannot see

The registry read-back creates projects and watches from a file in the team's own registry, so that file could name anyone's
repository.

- Before an entry is mirrored or re-pointed, a member of the team must be able to see the repository with their own account. An entry that fails the check is skipped and audited. An e2e test covers it.
- **Residual:** a watch reads with the App installation that covers the repository, not with one bound to the team. The check above, repeated for every watch (T9), is what keeps that safe.

### T3 (Medium): development defaults on a reachable server

Loopback mode allows an ephemeral seal key, `http` webhook endpoints, the in-process runner, mail previews and mail capture.

- `serve` refuses a loopback public URL (including `[::1]`) on a network bind without `ONE_DEV=1`.
- `GET /v1/mail/captured` answers only a loopback peer (`mail_capture_answers_only_this_machine`).
- The compose file publishes every port on `127.0.0.1`. Its database keeps a default password for that reason, and its header says what to set before serving anyone else.

### T4 (Medium): access that outlives its revocation on an open stream

- Console sockets and SSE streams watch the person's own topic and their teams' topics. A revoking event re-checks at once: a member removed or re-roled, a role edited or deleted, SSO changed, ownership transferred, a session revoked.
- Console sockets also re-check every minute, and an SSE stream ends after 15 minutes; a resumed stream starts with `lagged`.
- An SSE stream checks once more when it starts to watch, so a removal just after the request was allowed is not missed.
- **Proof:** `a_removed_member_loses_their_console_at_once`, `a_removed_member_loses_their_event_stream_at_once`, `a_member_removed_before_their_stream_is_read_loses_it`.

### T5 (Medium): outgoing webhooks reaching private addresses

- The host is resolved once, every answer is checked, and the delivery connects to exactly the checked addresses, with no proxy around the pin. DNS that answers differently the second time changes nothing.
- The refused ranges are in `crates/outbound/src/public.rs`: private, loopback, link-local, carrier-grade NAT, benchmarking, reserved and multicast addresses, the cloud metadata addresses, and the IPv6 forms that carry an IPv4 address.

### T6 (Medium): rewriting the audit log, or acting without a trace

- A trigger refuses `UPDATE`, `DELETE` and `TRUNCATE` on `one_audit`. With `ONE_DB_ROLES=split` or `isolated` no runtime login owns `one_audit` or the ledger, so the triggers cannot be disabled either (item 21).
- Staff changes (staff set and removed, step-up) commit with their audit row. Every other staff request fails closed: it is refused when its row cannot be written.
- An MCP call is recorded before it runs and refused if it cannot be, and a failed call adds `mcp.tool_failed` with the error kind. What an action changes is audited by the action, in its own transaction (`the_assistant_acts_through_actions_as_the_person`).

### T7 (Low): a caller naming its own address

The per-address limits are only as good as the address.

- A forwarding header is believed only when the socket peer is in `ONE_TRUSTED_PROXIES` (ranges, `*`, or `none`); from any other peer the peer is the caller. `ONE_CLIENT_IP_HEADER` names the one header those proxies write; every line of it is read, and its hops from the right past the trusted proxies' own.
- Off loopback, `serve` refuses to start without `ONE_TRUSTED_PROXIES`. The server reads both once and hands the rule to every request (`ever_one_http_api::ClientAddressRule`); no library crate reads the environment for it.
- **Residual:** a trusted proxy passes on a header the client wrote unless it overwrites it, so the origin must be reachable only through the proxy (a tunnel, authenticated origin pulls, or a network policy). With `*`, or an ingress that can be reached around the proxy, a caller still names its own address.

### T8 (Low): tokens in the database and in URLs

- The hosting sites' tokens (revalidate, framework views, log ingest) are sealed, with associated data naming the site.
- Refusals are logged by area, never by path, so a token in a path does not reach the platform's log (item 23).
- **Residual:** the framework's views take the site's token as `?t=`, which is the framework's contract. That request goes from the platform to the site; it never passes through a browser.

### T9 (Low): a watch outliving the access that created it

- GitHub watches re-check access every six hours. A watch that no member can see stops reading (`access_lost_at`, kept apart from the installation's suspend state) and resumes when a member can see the repository again. A check that fails (host or database down) changes nothing.
- A GitLab watch moves to another member who can see the project, or stops (spec 005 decision 7).

### T10 (Low): guessing a staff TOTP code in parallel

- A miss is counted before the code is judged, in one statement, so parallel guesses cannot pass the check together. Five misses lock step-up for 15 minutes (`staff_step_up_locks_after_five_wrong_codes`).

### T11 (Low): long sessions, and keys outside a team's sign-in rule

- A key records the sign-in method its issuer satisfied (`one_api_keys.auth_method`, and the CLI's and MCP's grants), and a team that requires a method refuses keys issued under any other: keys minted before the requirement stop working and say to issue a new one. Keys issued under a team's own SSO are revoked with its config or the person's identity, and CLI keys under it last 30 days (`enforcement_refuses_other_sessions_and_older_keys`, `removing_the_provider_revokes_its_sessions_proofs_and_keys`).
- **Residual:** item 11.

### T12 (Low): a fake checkout completing without its owner

- `payments-fake` is opt-in, and a checkout completes only for a person who holds `billing:manage` in its team.

### T13 (Low): operational endpoints telling too much

- With `ONE_METRICS_TOKEN` set, `/metrics` answers only with that token, and `/readyz` tells anyone else only whether the server is ready.
- **Residual:** `/v1/plugins` lists the installed plugins to anyone, without their variable names and storage.

### T14 (Low): the supply chain

- Advisories are gated in CI: `cargo deny` for crates, and `tools/npm-audit.mjs` for npm (high or critical in the production tree fails, except advisories only the static docs site reaches, which are listed; no report fails it).
- Every GitHub Action is pinned to a commit SHA. The image installs from the frozen lockfile and pins `EVER_CLI_VERSION`.

### T15 (Low): a cached response that carries a secret

- `/v1/*`, `/oauth/token` and `/api/projects/settings` answer with `Cache-Control: no-store`. An e2e test covers it.

### T16 (Low, and a binding rule): action input that does not match its schema

- `invoke` validates the input against the action's `input_schema()` before it runs, for every surface (constitution IX, R13).

### Smaller ones

- **S1. Event streams are capped.** On each process, at most 32 open streams for an account's browser sessions, or per address when signed out, plus 256 for everyone signed out together (the per-address cap is only as good as the address, T7). An API key (a CLI, CI, an MCP client) holds at most 4 of its own, and all of an account's keys together 16, never the browser's: a key the owner approved cannot keep their tabs offline. A slot is taken under all its holders or none, and released when the stream drops; one too many gets 429 (`crates/server/src/realtime.rs`). Covered by `streams_are_capped_per_holder_and_released_on_drop`, `keys_hold_their_own_streams_never_the_sessions` and `everyone_signed_out_shares_one_ceiling`, and end to end by `keys_at_their_stream_caps_leave_the_owners_pages_online` (five Bearer keys against the owner's topic, then the owner's cookie session).
- **S2. Device codes are limited per caller and per network.** A caller (an IPv4 address, an IPv6 /64) may have 5 codes waiting and ask for 20 in any sliding hour (the previous hour counts for what is still inside it, so the turn of a clock hour does not double it). A network (an IPv4 /24, an IPv6 /48) may have 500 waiting: a backstop against whoever holds a whole network's addresses, which takes 100 callers in it to fill, so people who share a network are not locked out by one of them. Past 100,000 waiting from everyone (the safety valve), a network that already holds its fair share (100,000 over the networks waiting, at least one) is refused; nobody's codes are ever deleted to admit anyone. What is waiting is checked first and read-only, so a refused request costs the caller nothing; then its hour is charged. The check and the insert are one transaction, serialised per network by an advisory lock, so concurrent requests cannot all pass a count just under a limit. Everyone's total is a per-process snapshot (every 10 s), never a count per request. The caller is kept as a hash (`device_codes.requester`). The limits are plugin settings (`{"cli": {...}}`). Expired codes are kept 15 minutes, so a polling CLI is told `expired_token`, and pruned every 15 minutes. The address comes from the shared `ever_one_http_api::client_ip`, which sign-in and MCP OAuth also use: a forwarding header only from a trusted proxy (T7), else the socket peer. Only a parsed address is believed (a port is dropped; NAT64, the well-known and the local-use prefix, is keyed by its IPv4), and anything else is one shared key that never reaches a log. Covered by `device_codes_are_limited_per_caller_and_per_network` and `past_the_valve_no_network_loses_its_codes`. **Residual:** unrelated people sharing one network share its 500 (one party needs 100 addresses there), and the address is only as good as T7.
- **S3. An implied email address is not a claimed one.** `ExternalIdentity::email_claimed` separates a stated claim (OIDC `email_verified`, GitHub's `verified`) from an implied one (Facebook). An implied address neither starts an account nor joins one, so no one can claim an address before its owner signs up: the person signs in by email link, then connects Facebook from settings, and the linked identity signs them in from then on. The refusal names no address, and is the same whether or not one has an account. Covered by `a_facebook_address_is_implied_not_claimed` and `an_implied_email_starts_no_account_and_joins_none`.
- **S4. The audit log is an admin read.** `audit:read` is in `ADMIN_READS` (`crates/tenancy/src/roles.rs`): admins and owners hold it, viewers and members do not, and a custom role may still grant it. The list of pending invitations names invitees too, so it needs `teams:invite` (admins and owners; `invite` is not a member's verb), and the Invitations tab shows only to those who hold it. Covered by `sign_in_teams_invitations_roles_keys_and_csrf`.
- **S5. Database errors never reach a client.** Every handler maps errors through `ApiError::from`.

## 6. Cross-cutting controls and residual risks

The numbers are cited from [threat-model.md](threat-model.md) and from the code. A number that is missing is answered in §5.

| # | Subject | What holds, and what is accepted |
|---|---|---|
| 1 | Runner choice (T1) | `local` is refused where it is not offered. **Accepted:** no operator allow-list for the other runners. |
| 2 | Registry read-back (T2) | A member must see the repository first. **Accepted:** installation tokens are chosen by repository, not bound to a team. |
| 5 | Webhook delivery (T5) | The checked address is pinned, with no proxy around it. |
| 6 | The audit log (T6) | Append-only by trigger; staff and MCP calls fail closed. |
| 7 | The client's address (T7) | Believed only from `ONE_TRUSTED_PROXIES`. **Accepted:** the origin must be reachable only through the proxy, which the operator arranges. |
| 9 | Watches (T9) | Access is re-checked every six hours. |
| 10 | Staff step-up (T10) | The lockout is atomic. |
| 11 | Session lifetime and key expiry (T11) | **Accepted:** a browser session lasts 30 days with no idle timeout, and a personal API key expires only if its owner sets a date. Both are revocable at once, and SSO sessions and CLI keys have shorter lives. |
| 14 | Supply chain (T14) | Advisories gated, actions and the CLI pinned, installs frozen. |
| 16 | Action input (T16) | Validated against its schema in `invoke`. |
| 17 | Proof that credentials rest only as hashes or ciphertext | `crates/server/src/e2e/proofs.rs`: `security_headers_and_cookie_attributes`, `a_signed_stripe_webhook_is_verified`, `secrets_rest_only_as_hashes_or_ciphertext`, `job_and_connection_tokens_rest_only_as_hashes_or_ciphertext`. Together the last two search every column of every base table, of any type, for: session tokens, API keys (whole and in parts), sign-in links, invitations, secret values, device codes, webhook secrets and a team's SSO client secret; MCP authorization codes, access and refresh tokens; console runner (relay), `EVER_AUTH_TOKEN` and OTLP tokens; task callback and `EVER_AUTH_TOKEN` tokens, also as queued for a BYO server's agent; BYO-server tokens (first and rotated), cloud enrolment and enrolled-server tokens and a connected cloud's API token; log ingest tokens; GitHub and GitLab access and refresh tokens from a stand-in host. The second searches each token whole and without its prefix, before any refresh or rotation replaces its row and again at the end. **Not covered by either proof:** hosting site tokens, GitLab hook secrets, staff TOTP secrets and Doppler tokens, which are sealed by the same means. |
| 18 | TLS to Postgres (V9) | **Accepted:** the server does not enforce it. An operator whose database is on another host sets `sslmode=verify-full` in `DATABASE_URL`. |
| 20 | Retiring a seal key (V6) | Every plugin that seals lists its columns and their AAD (`Plugin::sealed_columns`). `ever-one reseal --to <kid> [--dry-run]` re-seals each value not under the first key of `ONE_SEAL_KEYS` (compare-and-swap writes), seals plain hosting tokens on the way, and exits 2 while anything is left. It also re-seals the mail waiting in the job queue, parked mail included, skipping a job a worker holds (that one is left for the next run). Parked mail that a key the ring holds cannot open is reported but holds no key back; parked mail under a key the ring lacks is reported by that key's id (`parked_unheld`) and keeps the run from exiting 0. The ring is loaded as `serve` loads it, so the public test key is refused off loopback, by its bytes, under any id. Rotation: put the new key first, restart, run it, then drop the old key. `--to` must name the current key, a ring refuses two keys with one id, and the report counts what is left per key id. Covered by `reseal_moves_values_to_the_current_key`, `reseal_moves_waiting_mail_to_the_current_key`, `resealing_moves_a_value_to_the_current_key` and `a_key_id_is_used_once`. |
| 21 | Least privilege per plugin (V1, R14) | **Outbound.** `ever_one_outbound::builder` resolves only a plugin's declared hosts and its configured endpoints, and checks every redirect hop, IP literals included. Every plugin with a host list uses it, the OAuth login plugins among them (`OAuthProvider::limited_to`). A first URL with an IP literal skips resolution, which is how in-cluster Kubernetes is addressed. A system proxy is admitted with a warning, because the proxy then sees the target hosts. **Database** (spec 010): `ONE_DB_ROLES=off\|split\|isolated`, `off` by default. Roles, memberships, owners, grants and default privileges are reconciled from code (`crates/db/src/roles.rs`), never written into migrations; `ever-one db-roles bootstrap` runs once per database as a superuser and keeps a bridge for the login that owned everything before, and `ever-one migrate` runs as the migrator, each schema's migrations as its owner role. Proofs: `a_plugin_role_cannot_read_another_plugins_sealed_table`, `no_plugin_reaches_a_sealed_table_it_does_not_own`, `the_runtime_cannot_rewrite_history_or_change_the_schema`, `switching_back_to_off_keeps_working`, the integration tests in `crates/integration-tests/tests/roles.rs`, and the CI job `e2e-roles`, which runs the whole e2e suite in `isolated`. **Accepted:** with `off`, one login reaches every schema; `isolated` needs a session-mode path to the database (spec 010 §2.4). |
| 22 | The sign-in factor (V2) | **Accepted ASVS deviation:** an email link is the baseline factor for an ordinary account. Passkeys and TOTP exist, and a team may require them (spec 044). |
| 23 | Security events (V7) | Every event goes to the `ever_one::security` log target (`ever_one_http_api::SECURITY_LOG`): `sign_in` (email or provider, with account and address), `sign_in_failed` (a bad link, or a failed provider callback, with a fixed reason code such as `email_not_claimed`; the provider is named only if it is configured, and what the callback URL says is never logged), `sign_in_throttled`, `identity_linked`, `sign_out`, and `access_denied` for every 403 (method, caller, address and area). An event never carries a token, an email or a full path: a refusal names its area from a fixed vocabulary (`/v1/<installed plugin>`, the platform's own root routes, else `other`), because some paths carry tokens and every path is text the caller writes (`a_refusal_is_logged_by_area_never_by_path`). |
| 24 | The threat model (ASVS 1.1.2) | [threat-model.md](threat-model.md): assets, attackers, STRIDE per trust boundary with each control and its proof, accepted risks, and a checklist for a plugin that adds a boundary. |
| 25 | OAuth for MCP clients (spec 006 decision 9) | Revoking the client's key in Settings ends its grant at the next refresh, and `POST /oauth/mcp/revoke` (RFC 7009) ends it at once. Any spent refresh token, or a used code, revokes the grant. Errors are shown on the platform's page, never redirected. Registration is limited per address and in total, and unused clients and old codes are purged. The consent page names the destination host and marks the app as unverified. Approval is for the team the page named. Tokens are only for this installation's `/mcp` (`invalid_target`). Covered by `mcp_clients_sign_in_with_oauth`. |
