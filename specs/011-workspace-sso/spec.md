# Spec 011: Enterprise SSO per workspace (R24)

**Parent:**
- [spec 001](../001-platform/spec.md) and its [rules](../001-platform/rules.md): R24 (per-workspace OIDC with enforced sign-in, on the Enterprise plan) and R120 (what each plan includes).
- [security.md](../007-hardening/security.md): V2, §4 tenant isolation, and T11 (the reach of API keys).
- The [threat model](../007-hardening/threat-model.md), B8, which lists T-a to T-h with their controls and tests.

## 1. What this is

A team on the Enterprise plan connects its own OpenID Connect identity provider (IdP), and can require that its members sign in through it.

### 1.1 Two kinds of requirement

`one_workspaces.sso_provider` names the sign-in method a team requires. `TenancyAuthorizer` checks it after the membership check, in `authorize` and `effective_permissions` (`crates/tenancy/src/lib.rs`).

- **An installation-wide provider.** The value is the id of a `login-*` plugin, such as `google`. Set with `PUT /v1/teams/{team}/sso` (`crates/plugins/teams/src/lib.rs`). It means "signed in through Google": any account with a Google sign-in passes.
- **The team's own IdP.** The value is `sso:<config_id>`, set on the single sign-on page of the `sso-oidc` plugin. It means "signed in through *this team's* IdP". The rest of this spec is about it.

Turning either on needs the Enterprise plan (`GatedWork::Sso`) and a caller whose own session already satisfies the method, so nobody locks themselves out.

An installation-wide provider resolves the account differently (`crates/plugins/auth/src/lib.rs`): by the linked `(provider, subject)` first, and otherwise by a **verified provider email, to whichever account owns that address**. An email a provider only implies is verified never joins an existing account. That rule is right for providers the operator chose. It would be wrong for an IdP that a customer runs, which is why the two never share a path.

### 1.2 Scope of the feature

It is self-serve: one OIDC connection per team, the email domains it covers, and just-in-time (JIT) membership with a default role. SAML and SCIM are not part of it (§1.9).

### 1.3 The problem

A team's IdP is **run by that team's admins**. It can sign any `sub`, any `email` and `email_verified: true`, and it changes whenever they like. Every rule below starts from that fact.

| # | Threat | How it would happen |
|---|---|---|
| T-a | Account takeover by email | A per-team issuer whose email claims were matched to existing accounts asserts `ceo@other-company.com` as verified and is linked to that account. Every Enterprise team could take over any account. |
| T-b | Reach beyond the team | The IdP admin gets an account-wide session for a correctly linked person. That session reaches the person's other teams, personal workspace and account settings, plus account-level credentials: GitHub and GitLab connections are stored per account (`p_vcs_github.connections` is keyed by `account_id`). |
| T-c | Account pre-hijacking | JIT creates an account for an address the IdP does not own, such as `victim@gmail.com`. The real owner later signs in with an email link and lands in an account the IdP can also enter. |
| T-d | Subject collisions | Two teams' issuers assert the same `sub`. Or one configuration's issuer or client changes, and the new IdP reuses the old `sub` values. |
| T-e | SSRF | The issuer URL, and every endpoint its discovery document names, is customer input that the server fetches. |
| T-f | Mix-up, login CSRF and replay at the callback | A code from IdP B is sent to IdP A's token endpoint, a callback is replayed, or a flow is planted in someone else's browser. |
| T-g | Stale access | Sessions, proofs and keys outlive a configuration change, a member's removal, or the person being disabled at the IdP. |
| T-h | Lockout | The IdP breaks and nobody, not even the owner, can enter the team or turn SSO off. |

### 1.4 Invariants

These are what the tests in §3 prove.

- **I1. An SSO identity is `(config_id, sub)`.**
  - A configuration's `issuer` and `client_id` never change (D2).
  - A `sub` from one configuration never matches anything from another, and never matches a row in `one_identities`.
  - Per-team configurations are **never** registered in `IdentityProviders`, so the sign-in page and `/v1/auth/oauth/{id}/callback` never see them.
- **I2. An IdP assertion never joins an existing account by itself.** An `(config, sub)` binding to an account that already existed is created only by a link flow that starts and finishes in **that account's own account-wide browser session** (D3). Email is never used to find an existing account for SSO.
- **I3. JIT creates only new accounts, and only for unowned addresses in a domain the team has verified by DNS** (D4). It never adds an address to an existing account.
- **I4. A session created by SSO sign-in can reach only its team.**
  - Its principal is `Principal::WorkspaceSession { account, session, workspace }`.
  - Tenancy answers 404 for every other workspace.
  - Every account-level surface refuses it (D5).
- **I5. A proof covers one team only.** An account-wide session satisfies a team's requirement only through a proof row naming that team's method (`sso:<config_id>`), and the proof expires with the SSO session lifetime (D6).
- **I6. Keys must have been issued under the requirement.** An API key passes a team's requirement only if it was issued under that requirement (D9).
- **I7. Changes revoke what they invalidate.**
  - Deleting a configuration, or unlinking an identity, revokes in the same transaction the sessions, proofs and keys that depend on it.
  - Removing a member revokes their scoped sessions in that transaction too, and the member is not provisioned again until re-invited.
- **I8. Every server-side call to a customer IdP goes through the public-only client** (D11):
  - `https` only;
  - no private, loopback or link-local address, checked when the name is resolved, so a rebound name cannot slip through;
  - no redirects and no proxy;
  - bounded time and size.
- **I9. The client secret is sealed.** It is stored only under a declared sealed column with row-bound associated data (D12), and it is never returned.

### 1.5 The parts

1. **The plugin `sso-oidc`** (D1). It has:
   - the schema `p_sso_oidc` and the cargo feature `plugin-sso-oidc`;
   - the permission `sso-oidc:manage`: the plugin host requires a plugin's permissions to sit in its own namespace (`{id}:{verb}`);
   - routes under `/v1/sso-oidc`;
   - pages `/settings/sso`, `/sign-in/sso` and `/sso/connect`.
2. **In the core** (`ever-one-core`, `-auth`, `-tenancy` and `-http-api`):
   - the `WorkspaceSession` principal;
   - session scope, session proofs and the method each key was issued under;
   - the `sso-required` error kind;
   - one rule for every principal that is bound to a workspace: an API key and an SSO session.
3. **`ever-one-outbound::public`**: the public-only HTTP client, shared with every other plugin that calls an address a customer chose (webhooks, log drains, backup targets).
4. **`ever-one-oauth::oidc`**:
   - discovery that checks the issuer;
   - authorize URLs with a nonce;
   - client authentication by `client_secret_basic`, `client_secret_post` or `none`;
   - validation of the ID token's claims.
5. **`ever-one-dns-api::check_claimable_name`**: the rules for a name a team may claim, shared by `domains` and `sso-oidc`.
6. **A test plugin, `oidc-fake`** (D16): an in-process OIDC issuer for e2e tests and local development, opt-in and loopback-only.
7. **A web plugin, `@ever-one/plugin-sso-oidc`**, plus a shell gate for `sso-required` answers (D15).

### 1.6 Data model

**Core (`crates/auth/migrations`, the `core` set).**

```sql
-- A session created by a team's own IdP acts in that team only (spec 011, I4).
ALTER TABLE one_sessions ADD COLUMN IF NOT EXISTS scope_workspace_id TEXT;
CREATE INDEX IF NOT EXISTS one_sessions_method ON one_sessions (auth_method) WHERE revoked_at IS NULL;

-- Extra sign-in methods an account-wide session has proved since it began (spec 011, I5).
CREATE TABLE IF NOT EXISTS one_session_proofs (
    session_id TEXT        NOT NULL REFERENCES one_sessions(id) ON DELETE CASCADE,
    method     TEXT        NOT NULL,          -- `sso:<config_id>` or a login provider id
    proven_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (session_id, method)
);
CREATE INDEX IF NOT EXISTS one_session_proofs_method ON one_session_proofs (method);

-- The sign-in method the issuing principal satisfied in the key's workspace (spec 011, I6).
ALTER TABLE one_api_keys ADD COLUMN IF NOT EXISTS auth_method TEXT;
CREATE INDEX IF NOT EXISTS one_api_keys_method ON one_api_keys (auth_method) WHERE revoked_at IS NULL;
```

`one_workspaces.sso_provider` stays the **single source of truth** for enforcement:
- `NULL` means none;
- a login plugin id means installation-wide;
- `sso:<config_id>` means this team's IdP.

`sso-oidc` keeps no separate "enforced" column, so the two can never drift apart.

**Plugin (`crates/plugins/sso-oidc/migrations`, schema `p_sso_oidc`).**

```sql
-- One IdP per team (v1). `issuer` and `client_id` never change: a new IdP is a new row (D2).
CREATE TABLE IF NOT EXISTS p_sso_oidc.configs (
    id                     TEXT        PRIMARY KEY,           -- ULID; the method is `sso:<id>`
    workspace_id           TEXT        NOT NULL UNIQUE,
    label                  TEXT        NOT NULL,              -- "Acme SSO" (button text)
    issuer                 TEXT        NOT NULL,
    client_id              TEXT        NOT NULL,
    client_secret_sealed   TEXT,                              -- AAD `sso-oidc:{workspace_id}:{id}`; NULL = public client
    token_auth             TEXT        NOT NULL DEFAULT 'client_secret_basic'
                           CHECK (token_auth IN ('client_secret_basic', 'client_secret_post', 'none')),
    authorization_endpoint TEXT,                              -- from discovery, checked (D11)
    token_endpoint         TEXT,
    userinfo_endpoint      TEXT,
    signing_algs           TEXT[]      NOT NULL DEFAULT '{}',
    iss_param_supported    BOOLEAN     NOT NULL DEFAULT false,  -- RFC 9207
    metadata_checked_at    TIMESTAMPTZ,
    status                 TEXT        NOT NULL DEFAULT 'draft'
                           CHECK (status IN ('draft', 'active', 'disabled')),
    email_trust            TEXT        NOT NULL DEFAULT 'claim' CHECK (email_trust IN ('claim', 'domain')),
    jit_role               TEXT,                              -- NULL = invitations only (D7)
    session_hours          INT         NOT NULL DEFAULT 12 CHECK (session_hours BETWEEN 1 AND 720),
    created_by             TEXT        NOT NULL,
    created_at             TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at             TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Email domains the team proved by DNS (D4). A verified name belongs to one team.
CREATE TABLE IF NOT EXISTS p_sso_oidc.domains (
    id              TEXT        PRIMARY KEY,
    workspace_id    TEXT        NOT NULL,
    name            TEXT        NOT NULL,
    record_name     TEXT        NOT NULL,                     -- `_ever-sso.<name>`
    record_value    TEXT        NOT NULL,                     -- `ever-sso=<32 hex>`
    status          TEXT        NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'verified', 'failed')),
    verified_at     TIMESTAMPTZ,
    last_checked_at TIMESTAMPTZ,
    created_by      TEXT        NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, name)
);
CREATE UNIQUE INDEX IF NOT EXISTS domains_verified_once ON p_sso_oidc.domains (name) WHERE status = 'verified';

-- Bindings: which account a (config, sub) signs in as (I1). Never looked up by email.
CREATE TABLE IF NOT EXISTS p_sso_oidc.identities (
    config_id       TEXT        NOT NULL REFERENCES p_sso_oidc.configs(id) ON DELETE CASCADE,
    subject         TEXT        NOT NULL CHECK (length(subject) BETWEEN 1 AND 255),
    issuer          TEXT        NOT NULL,                     -- recorded for audit; equals the config's
    workspace_id    TEXT        NOT NULL,
    account_id      TEXT        NOT NULL,
    email           TEXT,                                     -- last asserted; display only
    via             TEXT        NOT NULL CHECK (via IN ('session', 'jit', 'invitation')),
    removed_at      TIMESTAMPTZ,                              -- member removed or left: no JIT until re-invited
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at    TIMESTAMPTZ,
    PRIMARY KEY (config_id, subject),
    UNIQUE (config_id, account_id)                            -- one IdP identity per account per team
);

-- One sign-in or link round trip: single use, ten minutes, bound to one config (D10).
CREATE TABLE IF NOT EXISTS p_sso_oidc.flows (
    state_hash      TEXT        PRIMARY KEY,                  -- SHA-256 of the state; the raw state is in the flow cookie
    config_id       TEXT        NOT NULL,
    workspace_id    TEXT        NOT NULL,
    verifier        TEXT        NOT NULL,
    nonce           TEXT        NOT NULL,
    redirect        TEXT,
    link_account_id TEXT,                                     -- set for a link (step-up) flow
    link_session_id TEXT,
    expires_at      TIMESTAMPTZ NOT NULL
);
```

`Plugin::sealed_columns` declares `p_sso_oidc.configs.client_secret_sealed`, keyed on `id`, with AAD `sso-oidc:{workspace_id}:{id}` and `seals_plain: false`.

Two other specs add to this schema: `configs.groups_claim`, the ID token claim that puts a member in the team's groups at each sign-in ([spec 044](../044-access-control/spec.md)), and `gate_flows`, for visitors of an app behind the team's IdP ([spec 027](../027-edge-domains-tls/spec.md)).

### 1.7 Routes

All routes are under `/v1/sso-oidc`. "Browser" means `Principal::Account` or `Principal::WorkspaceSession`. "Account-wide" means `Principal::Account` only.

| Route | Who | Gate | What it does |
|---|---|---|---|
| `GET /teams/{team}` | `sso-oidc:manage` | — | The config (never the secret; `has_secret`), the redirect URI, domains, the enforcement state (read from `one_workspaces`), whether the caller's session satisfies the method (`session_satisfies`), JIT, and link counts. |
| `POST /teams/{team}` | `sso-oidc:manage`, browser | `GatedWork::Sso`; a team, not a personal workspace | Creates a **draft**: `{label, issuer, client_id, client_secret?, token_auth?}`. Runs discovery (D11) and answers `{id, redirect_uri}`. |
| `PATCH /teams/{team}` | `sso-oidc:manage`, browser | `GatedWork::Sso` | Changes `label`, `client_secret` (rotation in place), `jit_role`, `session_hours` or `email_trust`. A request that tries to change `issuer` or `client_id` is refused (D2). |
| `POST /teams/{team}/refresh` | `sso-oidc:manage` | rate limit | Fetches the discovery document again. |
| `DELETE /teams/{team}` | `sso-oidc:manage`, browser | none (never gated) | Deletes the config, drops the requirement if it named this config, and revokes as I7 says. |
| `PUT /teams/{team}/enforcement` | on: `sso-oidc:manage`, browser. Off: `sso-oidc:manage` **or the owner without SSO** (D8) | on: `GatedWork::Sso`, `status = active`, and the caller's session already satisfies `sso:<id>` | Sets or clears `one_workspaces.sso_provider` through `tenancy::workspaces::set_sso`. |
| `GET` / `POST /teams/{team}/domains` and `POST …/{id}/verify`, `DELETE …/{id}` | `sso-oidc:manage` | rate limit on verify | DNS TXT domains (D4). |
| `GET /teams/{team}/identities`, `DELETE …/{account}` | `sso-oidc:manage` | — | Lists linked members and unlinks one, revoking that member's SSO sessions, proofs and keys. |
| `GET /required?team={id\|current}` | **membership only**: `permissions_of(workspace, account).is_some()` | — | Answers `{method, kind: "workspace"\|"installation", label, satisfied, start_url, connect_url}` for the shell gate. It cannot sit behind `check_sso`, because the gate exists for people who do not pass it. |
| `GET /start?config=\|team=\|email=&redirect=&link=1` | anyone; `link=1` needs an account-wide session that is a member | rate limit | Starts a flow (§1.8). Refuses a navigation that another site started. |
| `GET /callback/{config_id}` | the browser that started the flow | flow cookie | Finishes it (§1.8). |
| `GET /mine`, `DELETE /mine/{config_id}` | account-wide | — | The IdPs that can sign *me* in, and unlinking one myself (transparency for I2). |

The plugin offers **no assistant, MCP or CLI actions**: SSO setup takes a secret and is a browser task. Config writes refuse API keys. Reads accept a key that is scoped for `sso-oidc:manage`.

### 1.8 Flows

**Start** (`GET /start`):
1. **Refuse a cross-site start.** A `Sec-Fetch-Site` header other than `same-origin` or `none` is refused, so another site cannot plant a flow or force a link in this browser.
2. **Rate limit** (D14), and **find the config.** By `config`; by `team` (slug or id); or by `email`, where the domain is looked up in `p_sso_oidc.domains` with `status = 'verified'`. When no active config is found, redirect to `/sign-in/sso?error=…` with the same answer for every miss.
3. **`link=1`** needs a principal that is `Principal::Account` (account-wide) and a member of the config's team. It records `link_account_id` and `link_session_id`. A draft config serves only a link flow started by someone who may manage it: the admin's own test.
4. **Insert a flow** with a 256-bit state (stored hashed), a 256-bit nonce, a PKCE verifier, `safe_redirect(redirect)` and a ten-minute expiry. Set the flow cookie with `cookies::flow(state, "/v1/sso-oidc/callback", secure)`.
5. **Redirect (302)** to the stored `authorization_endpoint` with:
   - `response_type=code`, `client_id`, `redirect_uri={public}/v1/sso-oidc/callback/{config_id}`;
   - `scope=openid email profile`, `state`, `nonce`;
   - `code_challenge` with `code_challenge_method=S256`;
   - `login_hint` when an email was given.

   **No server-side fetch happens here.**

**Callback** (`GET /callback/{config_id}`):
1. An `error` parameter fails the flow. A refusal reaches the page as a fixed code (`/sign-in/sso?error=<code>`), never as text from the URL. The specific reason goes only to `ever_one::security` as `sign_in_failed`, `method=sso:<id>`, `reason=<code>`.
2. **Check the browser and the flow.**
   - The flow cookie must equal `state` (constant time).
   - `DELETE … WHERE state_hash = $1 AND expires_at > now() RETURNING …` makes the flow single use.
   - The flow's `config_id` must equal the path's: each config has its own redirect URI, which defeats mix-up (RFC 9700 §4.4.2.2).
   - When the IdP sends `iss`, it must equal the config's issuer exactly. When the issuer advertises `authorization_response_iss_parameter_supported`, `iss` is required (RFC 9207).
3. The config must still exist with `status IN ('draft', 'active')`. It is read `FOR SHARE`, and deleting a config locks it before revoking, so no session outlives the deletion.
4. **Exchange the code** at `token_endpoint` through the public-only client. Use the config's client authentication and send `code_verifier` and the same `redirect_uri`.
5. **Validate the ID token** (D10):
   - `iss` equals the config's issuer **exactly**;
   - `aud` contains `client_id`, and when there are several audiences, `azp == client_id`;
   - `exp > now - 60 s`, and `iat < now + 5 min`;
   - `nonce` equals the flow's nonce;
   - `alg` is in `signing_algs` and is not `none`;
   - `sub` is 1–255 characters.
6. **Find the email.** Take `email` and `email_verified` from the ID token. If the token has no `email`, fetch `userinfo` through the public-only client, which must return the same `sub` (OIDC Core §5.3.2).
7. **Resolve** in one transaction, using the table below (pure logic in `crates/plugins/sso-oidc/src/resolve.rs`). "Verified domain" means the email's domain is in a domain this team has verified. "Trusted email" means `email_verified == true`, or `email_trust = 'domain'` with the address in a verified domain (D4).

| # | Binding for `(config, sub)` | Flow | Email | Outcome |
|---|---|---|---|---|
| R1 | → account A (not deleted), not `removed_at` | sign-in | any | A must be a member of the team, else refuse ("you are not a member of Acme"). Create a **scoped session** for A. |
| R2 | → A | link from session S of account B | — | If B == A, add a proof to S. If B ≠ A, refuse ("this Acme identity is connected to another Ever account"). |
| R3 | none | link from S of B | any (unused) | If B already has a binding for this config, refuse. Otherwise B must be a member: insert the binding (`via=session`), add a proof to S, audit, and send B a notice. |
| R4 | none | sign-in | trusted, **owned by an existing account** | Refuse, and create nothing: "An account already uses this address. Sign in your usual way; Acme will then ask you to connect." Offer an email link whose redirect is `/sso/connect?config=<id>` (D3). |
| R5 | none | sign-in | trusted, unowned, verified domain, and `jit_role` set **or** a pending invitation to this team for that address | Create the account (address as primary) and a personal workspace. Insert the binding (`via=jit` or `invitation`). Add the membership (`jit_role`, or accept the invitation). Create a **scoped session**. |
| R6 | none | sign-in | trusted, unowned, verified domain, no JIT, no invitation | Refuse: "ask an Acme admin to invite you". |
| R7 | none | sign-in | missing, untrusted, or outside a verified domain | Refuse, and create no account (T-c). |
| R8 | → A with `removed_at` | sign-in | — | Refuse until A is re-invited. Joining again clears `removed_at`. |
| R9 | → a deleted account | any | — | Delete the binding, then treat the identity as having none. |

8. **Create the session.** R1 and R5 call:

   ```text
   sessions::create(account, Some(W), auth_method = "sso:<id>", scope = Some(W), ttl = session_hours)
   ```

   Then set the cookies and redirect (302) to the flow's `redirect`, or `/`. R2 and R3 keep the current session; the proof expires with `session_hours`.
9. **Log.** The security log gets `sign_in` or `identity_linked`, with method `sso:<id>`, the account and the address. A new account also gets an `auth.account_created` audit entry with `method: "sso"`.

**The gate.** A browser request into a team whose requirement the session does not meet gets 403 `urn:ever-one:sso-required`. The shell then:
1. calls `GET /v1/sso-oidc/required?team=current`;
2. offers **Continue with Acme SSO**, and to the owner also "Turn off the requirement" (D8):
   - `link=1` for an account-wide session, so the person keeps their other teams;
   - a plain start for a signed-out person.

For installation-wide requirements, the same gate links through `/v1/auth/oauth/{id}/start?link=1`. That link flow adds a proof as well (D6).

**Revocation (I7).** Each row runs in one transaction, which also writes the audit entry and publishes `team.sso_changed` on `team:{W}`. `team.sso_changed` is in the `REVOKING` lists of `crates/server/src/realtime.rs` and `crates/plugins/console/src/lib.rs`, so open streams and consoles are re-checked at once.

| Event | Sessions `auth_method = 'sso:<id>'` | Proofs `method = 'sso:<id>'` | Keys `auth_method = 'sso:<id>'` | Bindings | Requirement |
|---|---|---|---|---|---|
| Config deleted | revoked; `session.revoked` sent to each `user:` topic | deleted | revoked | deleted (cascade) | cleared if it named this config |
| Identity unlinked (by an admin, or by the person in `/mine`) | that account's: revoked | that account's sessions: deleted | that account's: revoked | the row is deleted | — |
| Member removed or left (`teams::remove_member`) | that account's sessions scoped to W: revoked, **in the teams transaction** (`sessions::revoke_scoped`) | — (the membership check fails first) | — (keys get 404 once the member is gone) | `removed_at` set by the `sso-oidc` consumer of `member.removed`, and cleared on `member.joined` | — |
| Secret rotated, label or JIT changed | kept | kept | kept | kept | — |
| Enforcement turned off | kept: still scoped, still valid | kept | kept | kept | cleared |
| A domain's verification lapses | kept | kept | kept | kept; JIT for that domain stops | — |
| The team is deleted | revoked | deleted | keys get 404 | the config, its domains and its bindings go (`team.deleted`) | — |

### 1.9 Not in scope

- **SAML.**
- **SCIM provisioning and deprovisioning.** An IdP-side deactivation takes effect at the next sign-in. Sessions are capped at `session_hours`, keys at 30 days (D9) and MCP grants at `session_hours`.
- **More than one IdP per team** (`UNIQUE (workspace_id)`).
- **IdP-initiated sign-in.** It is refused: every flow starts with a state this server issued.
- **Back-channel logout.**
- **Automatic sign-in by domain at `/sign-in`.** Email links keep working for every address; only the team requirement is enforced.

## 2. Decisions

### D1. Where it lives

A plugin of its own, `sso-oidc`, with its own schema `p_sso_oidc`.

- It fits "everything is a plugin" (`tools/check-crate-tiers.mjs`): the feature can be compiled out (`plugin-sso-oidc`), and plugins meet only through core and contracts.
- It owns the things that need an owner:
  - its sealed column and its declaration;
  - its outbound policy: `outbound_hosts: &["*"]` with the public-only client (D11);
  - its schedules (domain re-checks every 5 minutes, pruning flows every hour);
  - its consumer of membership and team events.
- `teams` stays about membership, and keeps the requirement for installation-wide providers.
- It is not a multi-tenant `login-oidc`. `login-*` providers register in `IdentityProviders`, which feeds the sign-in page and the account-wide account resolution. A per-team issuer must never enter that path (I1, T-a).

Manifest: `id: "sso-oidc"`, `permissions: &["sso-oidc:manage"]`.

The verb `manage` gives the token to admin and owner through the base-role rule (`crates/tenancy/src/roles.rs`). A custom role gets it only from someone who holds it (`ensure_can_grant`).

### D2. The identity key, and what may change

The key is `(config_id, sub)`, with `issuer` and `client_id` immutable.

- A `sub` is unique only within one issuer. With pairwise subjects (Microsoft Entra ID, for example), it is unique only per issuer and client. If either could be edited in place, the new IdP's `sub` values would land on the old bindings: an admin could repoint the issuer and sign in as any bound member (T-d).
- So a new issuer or a new client is a new config: new id, new method, new redirect URI. The old one is deleted with its revocations.
- The secret rotates in place.
- Because the key is the config id, two teams that trust the same issuer, even the same Google Workspace tenant, still get separate identities. `sso:<config_id>` cannot collide with a login provider id: `crates/oauth/src/login.rs` refuses `id` values containing `:`.

### D3. What an IdP assertion may do to an existing account

This is the core of the spec (T-a, T-b). **An existing account is linked only from its own session.** JIT is allowed only for new accounts.

- An existing account gains an SSO binding only when its owner, in their own account-wide session, completes the IdP login (R2, R3). So the IdP never decides *which* existing account it signs in as.
- Linking automatically by a trusted email in a verified domain would be defensible, because whoever controls `acme.com`'s DNS also controls its mail and could use email links anyway. But it would add a silent impersonation path, including of the team's owner, by an IdP admin who may not be an admin of the team. The link costs one click per existing member, once: the gate starts the link flow by itself.
- Separate "managed" accounts that never meet personal ones are not possible without breaking the uniqueness of `one_emails` (two accounts never share an address), which email-link sign-in depends on.

What this means for an existing account that is in other teams:
- Its other teams, its personal workspace and its account settings stay reachable only by the person's own sign-in methods.
- A session created later by SSO sign-in on that account is scoped to the one team (I4).
- A proof on the person's own session admits that one team (I5).
- The person sees every link in account settings (`/mine`), receives a mail notice when one is created, and can remove it. Removing it means they cannot enter that team while SSO is enforced.
- R4 tells someone who is signed out how to finish the link: sign in by email link, land on `/sso/connect`, and start the link flow there.

### D4. Verified email domains

A team proves an email domain with a DNS record made for this purpose, looked up through the `dns` contract.

- Accepting any trusted email without a verified domain would allow pre-hijacking (T-c).
- Reusing the `domains` plugin's verified hosting domains would couple sign-in authority to hosting. A team that verified `acme.com` for a website would also control `@acme.com` accounts, without saying so.
- The challenge is TXT `_ever-sso.<name>` = `ever-sso=<32 hex>`, looked up through `ever_one_dns_api::Resolvers` (`dns-doh` in production, `dns-fake` in tests).
- Names pass `check_claimable_name`: lower-cased, no IP, no wildcard, not a public suffix (`psl`), and not a platform zone.
- A verified name belongs to one team in the installation (the unique index).
- Matching is exact: `eng.acme.com` needs its own record.
- Pending names are re-checked every 5 minutes for 72 hours, as in `domains`; verified names daily. A record that disappears makes the name `failed`, which stops JIT for it (§1.8) but keeps existing bindings, since those never depended on the address.
- **Email trust.** By default (`email_trust = 'claim'`), the address must carry `email_verified: true`. Microsoft Entra ID sends no such claim. For a tenant-specific issuer, `email_trust = 'domain'` accepts an address in one of the team's verified domains without it. The team's own IdP vouching for the team's own domain adds nothing an attacker could use.

  The multi-tenant `common` issuer fails D10's exact `iss` check (its discovery document names `{tenantid}`), so the cross-tenant variant of this risk ("nOAuth") is closed.
- Domains are needed only for automatic onboarding (R5). A team without any can still use SSO through invitations and link flows (R3).

### D5. How a scoped session reaches tenancy

A variant of its own, `Principal::WorkspaceSession { account, session, workspace }`, because it fails closed.

- Many surfaces test for `Principal::Account` to mean "a person in a browser, account-wide": account settings, Git connections, staff tools, accepting an invitation, switching team. A scope field on that variant, or a scope kept only in the database, would silently admit a scoped session wherever someone forgot to look, and open T-b there.
- With a separate variant they refuse it until someone decides otherwise. Code that only needs to find a cookie session (the CSRF layer, the liveness re-checks) uses `Principal::session()` and `Principal::is_browser()`.

Helpers in `crates/core/src/principal.rs`:
- `session() -> Option<SessionId>`: `Account` or `WorkspaceSession`;
- `bound_workspace() -> Option<WorkspaceId>`: `ApiKey` or `WorkspaceSession`;
- `is_browser() -> bool`;
- `team_sso() -> bool`: whether the principal acts from a team's SSO session (below);
- `account()` covers every variant that stands for a person.

Enforcement in tenancy (`crates/tenancy/src/lib.rs`):
- `authorize` and `effective_permissions` follow one rule for keys and SSO sessions: a bound principal gets 404 for every workspace but its own.
- `active_workspace`: a bound session never falls back to the personal workspace.
- `check_sign_in_method`: when the workspace requires a method,
  - a browser session passes when it signed in with the method or holds an unexpired proof of it. Otherwise the answer is 403 `urn:ever-one:sso-required`;
  - an API key passes when it was issued under the method (D9). Otherwise the answer is 403 "this key was issued before the team required its sign-in method; issue a new one";
  - the assistant's next turn re-checks with the person's session (security.md §4).

The resolver (`crates/auth/src/resolver.rs`) builds `WorkspaceSession` when a session has a scope.

**The person's own Git token stays out of reach (T-b).** `Principal::team_sso()` is true for an SSO session itself, for a key approved from one (`one_api_keys.team_sso`, set by the CLI and MCP approvals) and for the assistant asked in one (`p_assistant.conversations.team_sso`). An ordinary CLI key, bound to its workspace too, is not one. For a `team_sso` principal:
- an approval cannot grant `github:token`, and `ever-auth` refuses its keys and reports GitHub as not connected;
- consoles and tasks it starts are marked `scoped` (`p_console.sessions.scoped`, `p_tasks.tasks.scoped`). They clone a public repository without credentials, refuse a private one up front ("start it from your full sign-in"), and their identities carry `JobIdentity::git = false`, which `ever-auth` refuses;
- it attaches read-only to a console started from someone's full sign-in;
- `projects` refuses to list the person's own owners and repositories, and to create or import a repository.

So work on a **private** repository from an SSO session needs the person's full sign-in. Server-side uses of the person's token behind `Access` (registry writes in `projects`, `secrets-github`) are not affected: the token never reaches the session or a program.

### D6. Step-up for account-wide sessions

Signing in to a team's IdP from an account-wide session adds a proof to that session (`one_session_proofs`); it does not replace the session.

- Replacing it would make a person in an SSO team plus their personal workspace, or in two SSO teams, sign in again at every switch.
- One session holds the person's own proof of account ownership and one proof per team. Each proof admits only the team whose method it names (I5) and expires after that config's `session_hours`.
- The same table lets an installation-wide requirement be satisfied by a link flow: linking the provider adds a proof.

### D7. Membership: JIT, invitations, removal

JIT is optional per config and off when a config is created. Invitations always work.

- `jit_role` may be `viewer`, `member` or a custom role the configuring admin may grant. `owner` and `admin` are refused.
- JIT runs only under R5's conditions.
- A pending invitation also authorises an SSO sign-in (R5 `via=invitation`) and is accepted in the same transaction.
- Removing or losing a member sets `removed_at` on their binding (through the `member.removed` consumer). An IdP that still lists them cannot bring them back by itself (R8). Joining again clears it (`member.joined`), so a re-invited person who accepts signs in by SSO as before.
- Linking (R3) and JIT never act on a personal workspace. Config creation refuses personal workspaces.

### D8. Enforcement and lockout

**Turning it on** needs all of the following:
- Enterprise (`GatedWork::Sso`);
- `status = active` (an admin finished a link flow through this config at least once);
- a browser caller whose own session already satisfies `sso:<id>`. A key cannot turn enforcement on.

The page shows how many members have not linked yet; they see the gate on their next visit.

**When the IdP is down, the owner can turn enforcement off from any signed-in browser session, loudly.**
- `PUT …/enforcement {enforced:false}` accepts the owner without the sign-in-method check, through the shared helper `TenancyAuthorizer::may_lift_sign_in_requirement`. The normal check is tried first.
- It is audited with `via: "owner-without-sso"`, publishes `team.sso_changed`, and mails every admin.
- Letting the owner bypass enforcement permanently would weaken it every day. Leaving it to staff would need a support ticket during an outage.

**Coexistence with `teams`.**
- `PUT /v1/teams/{team}/sso` handles installation-wide providers, and the owner can clear one in the same way.
- It refuses values starting with `sso:`, and refuses to replace or clear a requirement that starts with `sso:`: that one is turned off on the single sign-on page, which revokes and notifies as it should.

**A lapsed plan never weakens or breaks a team's sign-in.** On a downgrade, the config and enforcement keep working, and only creating, editing or turning enforcement on needs Enterprise again. The billing page says so.

### D9. API keys under a requirement

- Every issue path stores `one_api_keys.auth_method`:
  - the team's requirement, which the issuer has just satisfied, since issuing goes through `Access`;
  - otherwise the session's own method.
- The issue paths are account settings, the CLI device flow and the MCP grant. The device code and the MCP code record the approving session, and are exchanged only while it still satisfies the method.
- `check_sign_in_method` refuses a key whose method is not the requirement. So a key issued before SSO was turned on stops working, and so does one with no recorded method.
- A key issued under an `sso:` requirement expires within 30 days, whatever lifetime was asked for.
- An MCP grant issued under one cannot be refreshed past `session_hours` after its approval.
- Keys are revoked with their config (§1.8).

### D10. Validating what the IdP returns

The server validates the ID token's claims; the token arrives directly from the token endpoint over TLS.

- OIDC Core §3.1.3.7(6) allows TLS server validation in place of the signature for a token received directly from the token endpoint.
- The JWKS would come from the same issuer-controlled host over the same TLS, so verifying the signature would add nothing against the party that matters, the issuer, and would add key-rotation code.
- The userinfo answer alone, which installation-wide providers use (`OAuthProvider::exchange`), has no `nonce`, `aud` or `iss`.
- The checks are listed in §1.8, under the callback, and so is the requirement that userinfo return the same `sub`.
- **Login CSRF and mix-up:**
  - no flow starts from another site;
  - a flow cookie bound to the browser;
  - single-use state stored hashed;
  - PKCE S256 always, even with a client secret;
  - one redirect URI per config;
  - the RFC 9207 `iss` parameter when the issuer offers it.

`login-oidc` uses `OAuthProvider::discover`, which neither compares the discovery document's `issuer` with the configured one nor sends a nonce. Its issuer is configured by the operator, not by a customer.

### D11. Outbound calls to a customer's issuer

Every call goes through `ever-one-outbound::public`. A client that only lists the configured hosts would not be enough: a customer's issuer could resolve to `10.0.0.1`.

| Rule | How |
|---|---|
| Scheme | `https` only. `http` only on a loopback installation. The URL has no userinfo or fragment, has a host, and is at most 2,048 bytes. This applies to the issuer and to the authorization, token and userinfo endpoints. |
| Addresses | A custom `reqwest::dns::Resolve` resolves the name, then refuses the request if **any** answer is reserved. The reserved ranges are RFC 1918, loopback, link-local and the metadata range, CGNAT, `0/8`, `198.18/15`, `240/4`, multicast, ULA, NAT64, 6to4 and v4-mapped addresses. The connection goes only to the addresses checked, so a rebound name has no gap. An IP-literal URL is checked before connecting. |
| Redirects | None (`Policy::none()`). An OIDC endpoint that redirects is an error. |
| Proxy | `no_proxy()`: a proxy would resolve the name again, around the check. An installation behind a mandatory egress proxy cannot use SSO. |
| Time | Connect 3 s, total 10 s for each call. Setting `timeout_ms` exists for tests. |
| Size | Discovery, token and userinfo responses are read up to 64 KiB, and larger ones are refused. |
| Errors | People see coarse reasons only: unreachable, timed out, resolves to a private address, issuer mismatch, not a valid discovery document, refused the code. A fetched body is never echoed back. |
| Operator escape | Plugin config `{"allow_private": true}` for an IdP on a LAN (Keycloak on-prem). A loopback installation implies it. |
| Discovery | The document is fetched at create and refresh time, and daily by a schedule, never on the start path. `issuer` must equal the configured issuer exactly (OIDC Discovery §4.3). `authorization_endpoint`, `token_endpoint` and `userinfo_endpoint` pass the scheme rule. `code_challenge_methods_supported`, if present, must include `S256`. |

### D12. The client secret

- **Storage.** The secret is sealed with `Sealer::seal_str(secret, "sso-oidc:{workspace_id}:{id}")` in `client_secret_sealed`, and declared in `sealed_columns()`, so `ever-one reseal` covers it (`crates/plugin-api/src/sealed.rs`).
- **API.** It is write-only: the config view says only `has_secret`. It is never logged, never audited, never sent in an event, and never placed in a URL. It is sent only to the token endpoint, by HTTP Basic or a form post.
- **Public clients.** `token_auth = 'none'` is allowed, with PKCE only.
- It is sealed directly, as `webhooks` and `vcs-github` seal theirs. Envelope sealing with a per-value data key, as in `secrets-ever`, exists for bulk values a backend exports.

### D13. Session lifetime

- SSO sessions and proofs last `session_hours`: 12 by default, from 1 to 720. The default meets ASVS 3.3.2 (12 hours) for these teams.
- Account-wide sessions last `SESSION_TTL` (30 days, `crates/auth/src/sessions.rs`).
- `sessions::create` takes the scope and the lifetime as parameters.

### D14. Rate limits

They use `ever_one_auth::rate::hit`, as sign-in does.

| Bucket | Window | Limit | Why |
|---|---|---|---|
| `sso:start:ip:{ip}` | 1 h | 60 | The same as `oauth:ip`. |
| `sso:start:config:{id}` | 1 h | 600 | Keeps the server from being used to flood a customer's IdP. |
| `sso:lookup:ip:{ip}` | 1 h | 30 | `start?email=` would otherwise list which domains have SSO. |
| `sso:discover:ws:{workspace}` | 1 h | 20 | Create, refresh and test make outbound fetches. |
| `sso:verify:ws:{workspace}` | 1 h | 30 | DNS lookups. |

R4's email link goes through the ordinary email-link sign-in, with its limits.

### D15. Audit, events and the web

**Audit** (`ever_one_audit::record`, in the change's own transaction, `in_workspace(W)`). It never records the secret, a token or a code.

| Action | Data |
|---|---|
| `sso.config_created` | `{config, issuer, client_id, token_auth}` |
| `sso.config_updated` | `{config, changed: [...], secret_rotated: bool}` |
| `sso.config_refreshed` | `{config, ok, reason?}` |
| `sso.config_deleted` | `{config, sessions_revoked, keys_revoked, identities_removed}` |
| `sso.enforcement_changed` | `{config, enforced, via: "settings" \| "owner-without-sso"}` |
| `sso.domain_added` / `_verified` / `_failed` / `_removed` | `{domain}`. A failure by re-check is written as `System`. |
| `sso.jit_changed` | `{role}` |
| `sso.identity_linked` | `{account, via}` |
| `sso.identity_unlinked` | `{account, by: "admin" \| "self"}` |
| `auth.account_created` | `{method: "sso", config}` |
| `member.joined` | `{role, via: "sso-jit" \| "sso-invitation"}` |

**Security log** (`ever_one::security`): `sign_in`, `sign_in_failed` (with a reason code), `sign_in_throttled` and `identity_linked`, each with `method=sso:<id>`.

**Realtime.** On `team:{W}` the plugin publishes:
- `sso.config_changed {status}`;
- `sso.domain_changed {name, status}`;
- `team.sso_changed {provider}` when enforcement changes. That event is in the `REVOKING` lists, and `sso-oidc` also declares its fields in `event_fields`.

**Web.** The package `packages/plugins/sso-oidc`, listed in `apps/app/one.plugins.json`.

- **`/settings/sso`.** Nav group `team`, permission `sso-oidc:manage`, the same pattern as `/settings/webhooks`. Four steps on one page:
  1. **Identity provider.** Label, issuer URL, client ID and secret. After the draft exists, it shows the redirect URI to copy into the IdP, then **Test and connect my account** (a link flow; finishing it makes the config `active` and gives the admin a proof). A scoped session does not see that button.
  2. **Domains.** Add a domain. The page shows the TXT record with copy buttons and a Verify button. Each domain has a status chip and its next check time.
  3. **Members.** A JIT toggle and role select. A linked or not-linked list with Unlink.
  4. **Enforcement.** A toggle that is disabled until the caller's session holds the method. It warns "N members have not connected yet" and explains that the owner can always turn it off. A danger zone holds Delete.
- **`/sign-in/sso`.** Takes an email or a team slug, then starts the flow. `/sign-in` has a "Sign in with SSO" link.
- **`/sso/connect?config=`.** Signed in: a button that starts `link=1`. Signed out: sends the person to `/sign-in?redirect=` back here.
- **Shell gate.** `packages/shell/shell/src/sso-gate.tsx`, mounted in `shell.tsx`. Links to `/v1/…` routes carry `rel="external"`, so the client router leaves them to the server.
  - `packages/runtime/api-client/src/problem.ts` recognises the kind `sso-required`.
  - The gate replaces the page body with **This team requires Acme SSO** and a **Continue with Acme SSO** button.
  - A scoped session shows the chip **Signed in with Acme SSO: Acme only**, with **Use your full account** (sign out, then `/sign-in`).
  - `GET /v1/auth/me` answers `session: {method, scope_workspace_id}`, and `packages/runtime/session/src/index.ts` exposes it.
  - In a scoped session the shell hides account settings, the team switcher and "New team".
- **Team settings, Security tab** (`packages/plugins/teams/src/pages/team-settings.tsx`): the selector for installation-wide providers. When the requirement is `sso:…`, the selector is disabled and the tab links to `/settings/sso`.
- **Account settings.**
  - A **Single sign-on** card lists `/v1/sso-oidc/mine` with Unlink.
  - Sessions show their method and scope ("Acme SSO, Acme only").

### D16. A fake issuer for tests

A plugin, `oidc-fake`, in the style of `vcs-fake` and `model-fake`.

- The same issuer serves e2e tests, local development (to try the real pages) and the web plugin's browser checks.
- It is compiled into the server by default, as every other fake is, and stays off unless `"oidc-fake": {"enabled": true}` or `ONE_OIDC_FAKE=1`. It refuses to start unless the public URL is a loopback address, as mail capture does.
- It is mounted through `HttpSurface::root_router()` at `/oidc-fake/{tenant}/…`, so the issuer is `{public}/oidc-fake/{tenant}`. It serves:
  - `.well-known/openid-configuration`;
  - `authorize`, which approves the queued identity, or shows a small "who are you?" form in development;
  - `token`, which checks client authentication (Basic or post), a single-use code, PKCE S256 and the `redirect_uri`, and returns an RS256 `id_token` signed with an ephemeral key;
  - `userinfo` and `jwks`.
- Tests program it with `POST /oidc-fake/{tenant}/next {sub, email, email_verified, name}` and with knobs:
  - `issuer_override`, `discovery_redirect`, `delay_ms`, `oversize`;
  - `iss_param: none | right | wrong`;
  - `nonce: echo | omit | wrong`, `aud: right | wrong | multi_without_azp`;
  - `expired`.
- e2e tests use `served_app`, because the server must reach the issuer over TCP.

## 3. Acceptance and tests

R24 rests on four proofs: `sso_oidc_signs_in_jit_members_of_verified_domains`, `an_idp_cannot_claim_an_existing_account_by_email`, `an_sso_session_reaches_its_team_only` and `enforcement_refuses_other_sessions_and_older_keys`.

**E2E** (`crates/server/src/e2e/sso.rs`; the apps enable `oidc-fake` and `dns-fake`):

| Test | Proves |
|---|---|
| `sso_requires_enterprise_a_team_and_sso_manage` | Creating a config needs Enterprise; it refuses Hobby, member, viewer, a personal workspace and an API key writing. Deleting is never gated. |
| `sso_config_secrets_are_write_only_and_sealed` | No answer, event or audit row contains the secret; the column holds a sealed value under the declared AAD. |
| `sso_issuer_and_client_cannot_change_in_place` | A `PATCH` that changes `issuer` or `client_id` gets 400; rotating the secret keeps sessions. |
| `discovery_refuses_impostor_issuers_redirects_and_oversized_answers` | The fake's `issuer_override`, `discovery_redirect`, `oversize` and `delay_ms` knobs (the last past `timeout_ms`) are each refused with a coarse reason. |
| `discovery_refuses_private_addresses_off_loopback` | An app whose public URL is `https://one.example.test` refuses `http://` issuers, a `https://127.0.0.1` literal, and a name that resolves to loopback. |
| `domains_verify_by_txt_and_belong_to_one_team` | `dns-fake` records verify; a second team cannot verify the same name; a public suffix is refused; a removed record makes the name `failed` and stops JIT. |
| `sso_oidc_signs_in_jit_members_of_verified_domains` | An address in a verified domain creates an account, a personal workspace and a membership with `jit_role`, and a session with `auth_method = sso:<id>` scoped to the team. |
| `an_idp_cannot_claim_an_existing_account_by_email` | A victim account (in other teams) and an attacker team whose IdP asserts the victim's address, verified. Outside the team's domains: refused. Inside them: refused (R4). In both cases the victim has no binding, no new session and no audit change; the victim's teams answer 404 to everything the attacker holds. |
| `an_idp_cannot_create_accounts_outside_verified_domains` | Pre-hijacking: no account exists for an unverified-domain address afterwards, and an email-link sign-in for it creates a clean account. |
| `linking_needs_the_accounts_own_session` | `link=1` signed out gets 401. A callback carried into another account's browser is refused. A binding for another account is refused (R2). A second `sub` for the same account is refused. |
| `an_sso_session_reaches_its_team_only` | A scoped session gets 404 for the personal workspace and other teams. It is refused at `/v1/account/*`, `/v1/vcs-github/repos`, `POST /v1/teams`, invitation accept, `/switch` and the staff tools. `me` lists the one team. CSRF applies to it. |
| `a_step_up_admits_the_team_and_keeps_the_rest` | An email session gets `sso-required` in the team; a link flow adds a proof; the team, the personal workspace and other teams all work; the proof expires after `session_hours` (clock moved in the DB). |
| `the_same_subject_in_two_teams_is_two_people` | Two configs on one fake issuer with the same `sub` give two bindings, and each session reaches only its own team. |
| `the_callback_is_single_use_browser_bound_and_per_config` | Replay, a missing flow cookie, config A's state at config B's callback, an expired flow and a wrong RFC 9207 `iss` are each refused. |
| `id_token_claims_are_checked` | A wrong `aud`, multiple audiences without `azp`, an expired token, and a wrong or missing nonce are each refused. A userinfo `sub` that differs from the token's is refused. |
| `enforcement_needs_a_working_sso_session_first` | Turning it on without the method, with a draft config, or with a key is refused. |
| `enforcement_refuses_other_sessions_and_older_keys` | With enforcement on: an email session gets `sso-required`; a key issued before gets 403; a key issued after a step-up works; a CLI device key approved in a scoped session works and expires within 30 days. |
| `the_owner_can_always_turn_enforcement_off` | The owner, signed in by email, turns it off: audited `owner-without-sso`, with mail to admins. An admin without SSO cannot. |
| `removing_the_provider_revokes_its_sessions_proofs_and_keys` | Deleting the config: scoped sessions get 401, proofs and SSO keys are gone, and an open SSE stream ends at once (as `a_removed_member_loses_their_event_stream_at_once`). Unlinking one identity does the same for that account. |
| `a_removed_member_is_not_provisioned_again` | Remove, then sign in by SSO: refused (R8). Re-invite and accept: works again. |
| `invitations_admit_sso_sign_ins_without_jit` | With JIT off, a pending invitation in a verified domain gives an account, a membership and a scoped session. With an unverified domain, it is refused. |
| `sso_starts_and_lookups_are_rate_limited` | The `start` and `lookup` buckets answer 429. |
| `a_round_trip_starts_only_from_ever_one` | A cross-site navigation to `start` is refused. |
| `an_sso_session_never_reaches_the_persons_git_token` | A key approved in an SSO session cannot hold `github:token`, and `ever-auth` refuses it. |
| `work_started_from_an_sso_session_gets_no_git_token` | Consoles and tasks started from one clone public repositories without credentials and refuse private ones. |

**Other e2e tests:**
- `secrets_rest_only_as_hashes_or_ciphertext` has an SSO client secret among its values.
- `reseal_moves_values_to_the_current_key` covers `p_sso_oidc.configs.client_secret_sealed`.
- `requiring_sso_needs_the_enterprise_plan`: `teams` refuses `sso:` values.

**Unit tests:**
- `crates/core/src/principal.rs`: `bound_principals_name_their_workspace`, `a_workspace_session_is_a_browser_session`, `team_sso_follows_where_the_principal_came_from`.
- `crates/outbound/src/public.rs`:
  - `reserved_ranges_are_refused`;
  - `a_name_that_resolves_to_loopback_is_refused`;
  - `an_ip_literal_is_checked_before_connecting`;
  - `redirects_are_never_followed`;
  - `answers_over_the_cap_are_refused`;
  - `http_only_on_loopback_installations`.
- `crates/oauth/src/oidc.rs`:
  - `discovery_must_name_the_configured_issuer`;
  - `the_authorize_url_carries_nonce_pkce_and_login_hint`;
  - `id_token_claims_iss_aud_azp_exp_iat_nonce`;
  - `alg_none_and_malformed_tokens_are_refused`;
  - `client_auth_basic_post_or_none`.
- `crates/oauth/src/login.rs`: `login_ids_cannot_look_like_sso_methods`.
- `crates/contracts/dns/src/lib.rs`: `claimable_names_follow_the_domains_rules`.
- `crates/plugins/sso-oidc`:
  - `resolution_follows_the_table`, table-driven over R1–R9;
  - `the_method_is_sso_and_a_ulid`;
  - `jit_roles_exclude_owner_and_admin`;
  - `the_secret_aad_names_its_row`;
  - `the_manifest_is_valid`.
- `crates/plugins/oidc-fake`: `refuses_off_loopback`, `codes_are_single_use_and_pkce_bound`.

**Web:**
- `packages/plugins/sso-oidc/src/model.test.mjs`: the wizard state (enforcement is disabled until the session holds the method; the redirect URI appears only after the draft exists) and the gate's choice between `link=1` and a plain start.
- `apps/app/src/pages.a11y.test.tsx` covers `/settings/sso`, `/sign-in/sso` and the gate.

The `plugin-sso-oidc` feature can be turned off, and the server still builds.
