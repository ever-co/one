# Spec 010: Per-plugin database roles

**Parent:**
- [spec 007](../007-hardening/spec.md) and its [security document](../007-hardening/security.md): §6 item 21 (least privilege per plugin), V1, and T6 (the audit log).
- The [constitution](../../.specify/memory/constitution.md):
  - I: a manifest declares what a plugin needs, and the host grants only what is declared.
  - VIII: `docker compose up` is the app plus Postgres, and nothing else.
  - X: there is always a way back; here, the single-role mode stays.

## 1. What this is

Each plugin gets its own Postgres identity:
- a NOLOGIN **owner** role that owns its schema `p_<id>`;
- a NOLOGIN **app** role that holds what its code may do at run time.

Migrations run as the owner roles, through a separate migrator login. The running server connects through **login roles** that inherit only the app roles they serve. So a plugin's SQL reaches its own schema plus the core tables it declares, and nothing else.

Configuration chooses between three modes. The default, `off`, uses one login for everything.

### 1.1 One login: the `off` mode

**One pool.** `assemble` (`crates/server/src/app.rs`) opens one pool from `DATABASE_URL`, migrates through it, and puts it into the shared `Resources` that the host gives every plugin. Plugins take it with `cx.resources().require::<PgPool>(…)`.

**The runtime role owns everything.** `ever_one_db::apply` (`crates/db/src/migrate.rs`) creates each `p_<id>` schema and runs each migration as whoever `DATABASE_URL` names. That same role then serves requests, so it can `DROP`, `ALTER` and `TRUNCATE` any table.

**Schemas.** Migrations are forward-only, with checksums. That each plugin owns the schema named after it is a unit test (`every_plugin_owns_the_schema_named_after_it`); in `off`, Postgres does not enforce it. Two plugin ids differ from their crate names: `analytics-db` is `analytics` and owns `p_analytics`, and `flags-db` is `flags` and owns `p_flags`.

**Core tables** live in `public`, with the prefixes `one_` and `ledger_`. Their migration sets use the schema name `"core"`:
- `crates/db`: outbox, topic sequence, job queue, consumer offsets and failures;
- `crates/audit`;
- `crates/auth`: accounts, emails, identities, login links, OAuth states, sessions, API keys, rate limits;
- `crates/tenancy`: workspaces, memberships, roles and role bindings, groups, invitations;
- `crates/ledger`;
- `crates/programs`.

**How plugins meet.**
- No plugin's SQL names another plugin's schema.
- Plugins meet through contracts, and no contract crate depends on `sqlx`. So a provider always runs on the pool it captured at `init`. For example, `secrets` → `SecretsBackends` → `secrets-ever` runs on secrets-ever's own pool.
- What plugins do share is the **core tables**. They use them through helpers in `ever-one-db`, `-audit`, `-auth`, `-tenancy`, `-ledger` and `-programs`, which run on the **caller's** connection, and through some direct SQL. Appendix A lists every such path.

### 1.2 What any plugin's SQL can reach with one login

**Other plugins' secrets, and their writable state.** The tables that hold sealed values are the ones each plugin declares through `sealed_columns` (for example `p_secrets_ever.secret_values`, `p_vcs_github.connections`, `p_webhooks.endpoints`). Ciphertext alone is not a secret, because the key stays in the process. But the same tables are **writable**: `UPDATE p_webhooks.endpoints SET url = …` would send a team's future events to an attacker's host.

**The job queue.** `one_job.payload` holds the work of every plugin. Mail jobs, which carry sign-in links, are sealed (security.md §2); the rest is plain.

**History.** Triggers refuse `UPDATE`, `DELETE` and `TRUNCATE` on `one_audit` and on the ledger. But a runtime role that **owns** these tables can `ALTER TABLE … DISABLE TRIGGER` or drop the trigger first. No role can change or remove an entry only once no runtime role owns the table.

**How SQL could get there:**
- an injection in any plugin. Every query is parameterised, and `AssertSqlSafe(format!)` interpolates only constants (security.md V5);
- a plugin bug that queries a table it should not;
- a plugin written outside this repository.

**What roles do not stop.** Code running inside the process can read the environment (`DATABASE_URL`, `ONE_SEAL_KEYS`, the role key in §2.5) and the process's memory. Only running plugins out of process would contain that. All plugins are first-party and compiled in.

### 1.3 The modes

| Mode (`ONE_DB_ROLES`) | Runtime logins | Migrations run as | What a plugin's SQL can reach | Extra connections |
|---|---|---|---|---|
| `off` (default) | the `DATABASE_URL` user | the `DATABASE_URL` user | everything | none |
| `split` | one login, `one_login_all`, that inherits every app role | each schema's owner, through `one_migrator` | every app role's grants (the union), but no DDL, no `TRUNCATE`, and no way to disable triggers | none |
| `isolated` | one login per **domain**: by default the core and each plugin alone | the same as `split` | its own schema, the base core grants, and the core bundles it declares | one small lazy pool per domain (§2.3) |

### 1.4 Not in scope

- **Tenant isolation inside a plugin's own tables**, by row-level security on `workspace_id`. security.md §4 records this as per-handler discipline.
- **Which plugin may write which event type into the outbox.** Any plugin can write any topic.
- **A key or `Sealer` per plugin.**
- **Moving the core tables out of `public`** (§2.7).

## 2. Decisions

### 2.1 Scope: what the roles are for

The roles are not a boundary against plugin code itself: that cannot be met inside one process (§1.2). They serve three narrower goals:
- containing SQL, whether from injection or from a mistake;
- separating schema changes from serving requests;
- making "a plugin owns its schema, and only its schema" a rule that Postgres enforces.

`isolated` closes all three examples in §1.2; `split` closes the third. The roles also turn the least-privilege manifest from a declaration into an enforced rule.

### 2.2 The role model

For each plugin there is a NOLOGIN owner role and a NOLOGIN app role. Login roles are separate and map to domains. A migrator login does the migrations.

- One role per plugin that both owns its schema and serves requests would give the runtime DDL rights again.
- A migrator that owned every schema would let one plugin's migration change another plugin's schema, and leave the `REFERENCES` rights into core tables implicit.

The prefix is `ONE_DB_ROLE_PREFIX`, default `one`. A `-` in a plugin id becomes `_`. A unit test checks that every name fits Postgres's 63-byte limit.

| Role | LOGIN | Owns, or holds | Member of |
|---|---|---|---|
| `one_owner_core` | no | every `one_*` and `ledger_*` table, `one_migrations`, and the core trigger functions | — |
| `one_owner_<id>` (one per plugin with a schema) | no | schema `p_<id>` and every object in it. Also holds `REFERENCES (id)` on `one_accounts` and `one_workspaces`, which plugin foreign keys need (Appendix A.4). | — |
| `one_app_core` | no | the core runtime's DML on core tables (§2.7) | — |
| `one_base` | no | the grants every plugin needs (Appendix B) | — |
| `one_bundle_<name>` | no | one core-access bundle (§2.8, Appendix B) | — |
| `one_app_<id>` (one per plugin) | no | `USAGE` on `p_<id>`; `SELECT`, `INSERT`, `UPDATE` and `DELETE` on its tables; `USAGE` on its sequences. Never `TRUNCATE`, `REFERENCES` or `TRIGGER`. | `one_base`, plus its declared bundles |
| `one_login_<domain>` | yes | nothing directly | the app roles of the plugins in that domain, `WITH INHERIT TRUE, SET FALSE` (Postgres 16) |
| `one_login_all` (`split` only) | yes | nothing directly | `one_app_core` and every `one_app_<id>`, with the same options |
| `one_migrator` | yes, `CREATEROLE` | `CREATE` on the database; `SELECT`, `INSERT` and `UPDATE` on `one_migrations` | every owner role, `WITH INHERIT FALSE, SET TRUE` |

How the roles behave:
- **Login roles** cannot `SET ROLE` to anything, and they hold no privilege of their own. So `RESET ROLE` gains nothing.
- **The migrator** acts as an owner only by `SET ROLE`. Everything a migration creates is therefore owned by that schema's owner, with no `ALTER … OWNER` afterwards.
- **Every plugin gets an app role, even one without a schema.** A plugin such as `auth`, `account` or `teams` works entirely on core tables, through the base grants and its bundles.
- **A plugin that never queries** has an app role and a lazy pool that never connects.

### 2.3 How a connection takes a plugin's identity

There is a login role per *domain*. A domain is a set of plugins, and by default each plugin is a domain on its own. There is one pool per domain. `split` is the special case of a single domain that also contains the core.

Symbols:

| Symbol | Meaning |
|---|---|
| C | `ONE_DB_MAX_CONNECTIONS`, the core pool: at least 3. The server refuses less, because a discovery adoption holds three connections at once (spec 080). |
| m | the per-domain pool size: at least the number of `discovery`, `resources` and `projects` that one domain serves. The server refuses less, because one call holds a connection of each at once. |
| D | domains that hold a pool: by default, one per plugin that takes `PgPool` |
| L | LISTEN connections outside the pools |

Processes also listen. The program engine's worker (in `worker`, and in `serve` with the worker) listens on a connection of its own, opened as the core pool's role but outside the core pool, so it takes none of the core pool's connections (`ever_one_db::listener`, `crates/programs/src/worker.rs`). So does the compute plugin's command relay when the compute plugin runs, beside its domain pool, so a pool of one still serves queries (`crates/plugins/compute/src/relay.rs`). L counts them: 1, plus 1 for the relay. The `serve` fan-out's LISTEN (`crates/server/src/fanout.rs`) is one of the core pool's C connections: a `serve` process has C − 1 for queries, and one that only serves counts one more than it can open.

| Mode | Client connections per process, at most | Login roles | Isolation |
|---|---|---|---|
| `off` | C + L | 1 | none |
| `split` | C + L | 1 | none between plugins; DDL is separated |
| `isolated`, default map | C + D·m + L | one per domain, and the core's | **hard**: no SQL on a connection can take on another domain's identity |

**Why not one shared pool that runs `SET ROLE` at each checkout.** The shared login would have to be a member of every app role, so any SQL on that connection could undo the switch with `RESET ROLE`, `SET ROLE one_app_<other>` or `SELECT set_config('role', …, false)`. It would contain mistakes and single-statement injection, not code that can run statements of its own choosing. The identity also has to follow the code that **owns** the pool, not the task that is running: a request to `secrets` runs secrets-ever's backend through the contract, so a role set per task would be the wrong one.

**The pooler in front of Postgres matters.**
- In session mode, every open client connection pins a server connection, idle or not.
- PgBouncer keeps a separate server pool for each (user, database) pair, so every login role is one more pool competing for the same cap.

Pools:
- Each domain's pool is lazy, with `min_connections(0)`, `max_connections(m)` and `idle_timeout` from configuration (defaults: m = 2, 30 s).
- Each sets `application_name = ever-one/<domain>`, so `pg_stat_activity` shows which plugin holds a connection.
- At boot each domain's login is checked on one connection, which is closed again rather than kept warm. A process at rest therefore holds no connection per domain, only what its plugins use.
- At boot, when `ONE_DB_CONNECTION_BUDGET` is set, the server refuses to start if C + D·m + L exceeds it, and prints that sum.

`ONE_DB_DOMAINS` is a JSON object:
- each key is a domain name, `[a-z][a-z0-9_]{0,20}`;
- each value is a list of plugin ids, or `"*"` for every plugin not listed elsewhere (at most one `"*"`);
- a plugin may appear once;
- an unlisted plugin is a domain on its own;
- `core` is always a domain of its own, except in `split`. Putting a plugin in with the core would give that plugin the core's reach: token hashes and job payloads.

### 2.4 Choosing a mode behind a pooler

**Worked example.** One process, C = 4, m = 1 and L = 2 (the worker and the compute relay). The last column counts the plugins of a build that takes 36 domains:

| Mode | Client connections of the process |
|---|---|
| `off` or `split` | 4 + 2 = 6 |
| `isolated`, default map | 4 + 36 + 2 = **42** |
| `isolated`, the eight plugins with the most sensitive sealed data apart, `discovery`, `resources` and `projects` apart, and the rest together | 4 + 12 + 2 = **18** |

Those three stay apart because one call holds a connection of each at once: making a resource asks for its project inside its transaction, and a discovery adoption holds its guard around that. A domain holding two or three of them needs m of 2 or 3, and the server refuses a smaller pool (spec 080). Putting them in the rest's domain at m = 3 instead would cost 4 + 3·9 + 2 = 33.

- **`split` costs no connections**, and it closes the DDL and history gap. It suits an installation whose pooler runs in session mode with few server slots.
- **`isolated` needs room**: connections to spare, a domain map that groups plugins, or a **transaction-mode** pooler for the plugin domains through `ONE_DB_PLUGIN_URL`.

**Why a transaction pooler works for the plugin domains:**
- The core keeps a session-mode path. It needs LISTEN for fan-out, and a session advisory lock for migrations.
- Plugin code uses no session state: no session advisory locks, no LISTEN, no `SET`. (The one exception is the compute relay's LISTEN, on a connection of its own outside the pool; through a transaction pooler it hears nothing and its sweep picks the commands up.) The ledger's locks are transaction-level.
- sqlx's named prepared statements need PgBouncer 1.21 or later with `max_prepared_statements` > 0.
- PgBouncer still keeps a pool per login role, so that pooler's cap and pool sizes must be set with D in mind.
- `ever-one loadtest --scale 0.05 --db-roles isolated` measures it against spec 007's p99 budgets.

### 2.5 Credentials for the login roles

Each password is derived from one key, `ONE_DB_ROLE_KEY` (32 bytes, base64). The password for a role is `base64url(HMAC-SHA256(key, "ever-one/db-role/v1/" + role))`.

- The server needs one more secret, kept like `ONE_SEAL_KEYS`.
- A password that leaks through a log or `psql` history opens one domain only.
- The process holds every domain's credentials whichever way they are made (§1.2), so one secret per login role would add operational work and no protection.

How the passwords are set:
- `one_migrator` sets each password as a **SCRAM-SHA-256 verifier computed in Rust**, using `ring`'s PBKDF2 and HMAC. A plain `PASSWORD '…'` would be written to the server log whenever `log_statement` covers DDL.
- A password is set when its role is created, or on `--rotate-passwords`.
- **Rotation:** run `ever-one migrate --rotate-passwords` with the new key, then restart. Open connections survive, because Postgres checks passwords only when connecting. A process that has not restarted cannot open new ones.

What the server reads in role modes:
- **From `DATABASE_URL`:** host, port, database name and TLS settings. Its user must be the core login (`one_login_core`, or `one_login_all` in `split`), or absent.
- **Passwords:** an absent password is derived.
- **Plugin domains:** they use the same address, or `ONE_DB_PLUGIN_URL` when it is set.
- **Break-glass:** `ever-one db-roles password <role>` prints one derived password.
- **Several installations on one cluster** need different prefixes (`ONE_DB_ROLE_PREFIX=one_stage`), because roles belong to the whole cluster.

### 2.6 Migrations, provisioning and grants

A migrator does the migrations and reconciles roles and grants from the code. The runtime only checks that migrations are current. A superuser bootstraps the database once.

**1. Bootstrap, once per database: `ever-one db-roles bootstrap`.**
- It runs as a superuser (`ONE_DB_ADMIN_URL`).
- It creates `one_migrator`, or adopts it if a managed role of that name already exists.
- It grants the migrator `CREATE` on the database.
- Every role it creates is granted to the migrator `WITH ADMIN OPTION`, so later reconciles can manage memberships. Roles the migrator creates itself get that from Postgres 16's `CREATEROLE` rules.
- It creates the owner roles and hands every existing object over from the previous owner L:
  - for each schema: `ALTER SCHEMA … OWNER`, then `ALTER TABLE`, `SEQUENCE`, `VIEW` and `FUNCTION … OWNER` for each object in it;
  - in `public`: only objects named `one\_%` or `ledger\_%`.
- It then keeps a **legacy bridge**: `GRANT one_owner_* TO L`, inherited. With the bridge in place, `ONE_DB_ROLES=off` and the previous `DATABASE_URL` still work unchanged, which gives an instant way back (§2.10).
- A superuser is needed because handing ownership over requires being, or being able to become, both the old owner and the new one.

**2. Every deploy: `ever-one migrate` in role modes, as `one_migrator` through `ONE_DB_MIGRATE_URL`.**
- Under the migration advisory lock, it first **reconciles roles and grants**, then applies the migrations.
- Reconciling has two halves, in `crates/db/src/roles.rs`:
  - a pure planner turns the plan's inputs into the desired roles, memberships, owners, grants and default privileges;
  - a differ reads `pg_roles`, `pg_auth_members`, schema and table owners, table and column ACLs (`aclexplode`) and `pg_default_acl`, then issues only what is missing.
- So a boot with nothing to change issues no DDL, and `--dry-run` prints the SQL instead of running it.
- Grants are issued under `SET ROLE` to the owner of the object.
- Privileges that roles under the prefix hold on managed objects, but that the plan no longer lists, are revoked. Roles outside the prefix are never touched.
- Roles of plugins that were compiled out are reported, never dropped (constitution X).

**3. Migrating as the owner: `ever_one_db::apply_as(pool, set, owner)`.**
- `apply` is `apply_as(…, None)`.
- With an owner, the sequence is:
  1. the bookkeeping table is created by bootstrap, never by `apply_as`. Postgres checks `CREATE` on the schema before it notices that the table exists, so `CREATE TABLE IF NOT EXISTS one_migrations` would fail for an owner role;
  2. a missing schema is made with `CREATE SCHEMA p_<id> AUTHORIZATION one_owner_<id>`;
  3. each migration runs as `BEGIN; SET LOCAL ROLE one_owner_<id>; <sql>; RESET ROLE; INSERT INTO one_migrations …; COMMIT`.
- A migration that reaches outside its schema then fails with 42501.
- **Grants never go into migration files**, for three reasons:
  - those files are forward-only and checksummed;
  - they also run in `off` mode;
  - they cannot name roles that might not exist.

**4. The runtime in role modes.**
- With `ONE_DB_MIGRATE_URL` set, `serve` migrates at boot (a convenience for development).
- Either way it checks `ever_one_db::pending(…)`. That needs `SELECT` on `one_migrations` for `one_app_core`. If anything is unapplied or changed, it refuses to start and says to run `ever-one migrate`.
- In Kubernetes, `ever-one migrate` runs as an init container or Job holding the migrator secret. The serve and worker pods never hold it.

**Default privileges for plugin schemas.** Per schema:

```sql
ALTER DEFAULT PRIVILEGES FOR ROLE one_owner_<id> IN SCHEMA p_<id>
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO one_app_<id>;
```

The same is done for sequences (`USAGE`, `SELECT`), plus `GRANT USAGE ON SCHEMA`. A new table in a plugin's migration is therefore usable by that plugin at once, and by nothing else.

**Core grants are listed table by table** (Appendix B). They have no default privileges. A test (§3) fails when a new core table has no grant, in the same style as the residency guard.

### 2.7 Core tables: ownership and the core runtime role

The core tables stay in `public`:
- `one_owner_core` owns them;
- `one_app_core` holds the core runtime's rights;
- plugins reach them through `one_base` and the bundles;
- `CREATE` on `public` is revoked from `PUBLIC` (already the default on Postgres 15 and later).

A `core` schema with a search path would change every SQL string that names one for no gain in privileges.

**`one_app_core`** gets `SELECT`, `INSERT`, `UPDATE` and `DELETE` on the core tables, with these exceptions:
- `one_audit` and the four `ledger_*` tables: no rights at all. No core code path reads or writes them. The plugins that need them get them through the base and their bundles;
- `one_migrations`: `SELECT` only;
- no `TRUNCATE` anywhere.

It serves the session resolver, `TenancyAuthorizer`, the fan-out, the worker (claim, complete and park jobs, and the consumer offsets), the program engine, `/v1/actions`, the SSE re-check and `/readyz`.

**`one_app_core` gets no access to any `p_*` schema.** `ever-one reseal` runs each plugin's columns on that plugin's own pool.

**On T6:** the triggers on `one_audit` and the ledger cannot be disabled by any runtime role, because none of them is the owner.

### 2.8 Reads and writes across the boundary

Access to core tables is by column-level `GRANT`s, grouped into a base every plugin gets plus named bundles that a plugin declares.

- It needs no views and no `SECURITY DEFINER` functions, so plugins and core helpers keep their SQL.
- Column grants keep the dangerous columns out of reach:
  - `one_sessions.token_hash`;
  - `one_job.payload`;
  - `one_api_keys.key_hash` (only plugins declaring `ApiKeys` can read it);
  - `one_outbox.data`.

Appendix A lists every path across the boundary, and Appendix B the grants. The isolated e2e suite (§3) is the authoritative check: a missing grant fails with 42501.

### 2.9 Handing pools to plugins

The host gives **each plugin its own view of `Resources`**, in which the `PgPool` slot holds that plugin's pool. A plugin declares its core needs with a defaulted trait method.

| Where | What |
|---|---|
| `crates/plugin-api/src/database.rs` (pure data, no `sqlx`) | `pub enum CoreAccess { Directory, Identity, AccountSelf, Teams, ApiKeys, OAuthStates, AuditRead, Ledger, RateLimits, CredentialRead, Programs }` |
| `crates/plugin-api/src/lib.rs` | `fn core_access(&self) -> &'static [CoreAccess] { &[] }` on `Plugin`, beside `sealed_columns` |
| `crates/plugin-host/src/lib.rs` | `PluginHost::set_resources_for(id, Resources)`. `start()` uses the plugin's own entry when there is one. |
| `crates/db/src/roles.rs` | the mapping from each bundle to SQL |

- **Fail-closed.** In `isolated`, the shared `Resources` has **no** `PgPool`. A plugin started without its own entry fails at boot with the `require` error naming it. It never falls back to the core pool.
- **Other resources** use the core pool: `TenancyAuthorizer`, `SessionResolver` and the contract registries. None of them exposes the pool.
- **Listing.** `ever-one plugins` lists each plugin's `core_access`, so the declarations are reviewable like `outbound_hosts`.

Declarations:

| Plugin | `core_access()` |
|---|---|
| `auth` | `Identity`, `Directory` |
| `account` | `AccountSelf`, `ApiKeys`, `Directory` |
| `teams` | `Teams`, `Directory`, `AuditRead`, `ApiKeys` |
| `sso-oidc` | `Identity`, `Teams`, `ApiKeys`, `Directory`, `RateLimits` |
| `admin` | `Directory`, `AuditRead` |
| `billing` | `Directory`, `AuditRead`, `Ledger` |
| `cli` | `ApiKeys`, `RateLimits` |
| `mcp` | `ApiKeys` |
| `ever-auth` | `Directory`, `CredentialRead`, `RateLimits` |
| `collaboration`, `console`, `notifications`, `projects`, `search`, `tasks` | `Directory` |
| `vcs-github`, `vcs-gitlab` | `OAuthStates` |
| `sources` | `Programs`, `OAuthStates` |
| `accounts`, `deploy-flow` | `Programs`, `RateLimits` |
| every other plugin that defines durable programs (spec 023) | `Programs` |

### 2.10 Configuration, switching and switching back

Every variable is optional. With `ONE_DB_ROLES` unset, one login does everything.

| Variable | Default | Meaning |
|---|---|---|
| `ONE_DB_ROLES` | `off` | `off`, `split` or `isolated` |
| `ONE_DB_ROLE_KEY` | — | Required in role modes. The key that passwords are derived from (§2.5). |
| `ONE_DB_ROLE_PREFIX` | `one` | Prefix for role names |
| `ONE_DB_MIGRATE_URL` | — | The migrator's URL, for `ever-one migrate` and for migrating at boot |
| `ONE_DB_ADMIN_URL` | — | A superuser, for `db-roles bootstrap`, `retire-legacy` and `revert` only |
| `ONE_DB_PLUGIN_URL` | `DATABASE_URL` | The address the plugin domains connect to, for example a transaction pooler |
| `ONE_DB_DOMAINS` | `{}`, one domain per plugin | The domain map (§2.3) |
| `ONE_DB_PLUGIN_MAX_CONNECTIONS` | `2` | m, per domain pool (see the symbols above for its floor) |
| `ONE_DB_PLUGIN_IDLE_SECONDS` | `30` | Idle timeout for domain pools |
| `ONE_DB_CONNECTION_BUDGET` | — | If set, refuse to start when C + D·m + L exceeds it |

**Switching an installation from `off` to a role mode:**
1. `ever-one db-roles bootstrap`, once, as a superuser.
2. `ever-one migrate` as the migrator, with `ONE_DB_ROLES` and `ONE_DB_ROLE_KEY` set. The migrator connects to Postgres directly, outside a pooler's cap.
3. Restart the processes with the same two variables, and `DATABASE_URL` naming the core login or no user.

A session-mode pooler may keep the previous user's idle server connections until its own idle timeout, so switch when the installation is quiet.

**Switching back:**
- **While the legacy bridge is in place:** set `ONE_DB_ROLES=off`, point `DATABASE_URL` back at L, and restart. No DDL is needed.
  - Objects that `off` creates afterwards are owned by L.
  - The next reconcile in a role mode hands them over again.
- **`ever-one db-roles retire-legacy`** revokes the bridge, and can also set L to `NOLOGIN`.
- **After that:** `ever-one db-roles revert`, as a superuser, runs `REASSIGN OWNED BY one_owner_* TO L` in this database, which restores the ownership from before bootstrap exactly.

### 2.11 Development and test setup

**`justfile`.**
- `just db-roles` bootstraps the development database and migrates it, with the compose superuser as both the admin and the legacy owner. The legacy bridge keeps `just api` in `off` working.
- `just api-isolated` is `just api` with `ONE_DB_ROLES=isolated`. Its role key is fixed and for development only, like the database's password.
- `just e2e-roles [split|isolated]` runs the e2e suite in a role mode.

**Postgres version.** Postgres 16 or later is required for the role modes, for `GRANT … WITH INHERIT/SET` and the narrower `CREATEROLE`. Compose and CI run 17.

**The e2e harness (`crates/server/src/e2e.rs`).**
- **`ONE_E2E_DB_ROLES`** (`off` by default; `split` or `isolated`) runs the whole suite in a role mode:
  - The harness creates the database `one_e2e_<mode>` once, with the CI and development superuser as admin.
  - It bootstraps that database with the prefix `one_e2e`, under a process-wide `OnceCell` and the migration advisory lock.
  - Every app then connects through the domain logins.
  - Roles belong to the whole cluster, hence the separate prefix and database. A developer's database is left alone.
- **`ONE_E2E_APPS_AT_ONCE`** is 10 by default, and 2 in `isolated`, where each app also holds a pool per domain.
- **`App::inspect()`** returns `state.pool` in `off`, and in role modes an admin pool on the role database. Every direct read or write of a `p_*` table in a test uses it, and so do the two catalog checks, the residency guard and the sealed-value sweep. Both read `information_schema.columns`, which shows only the columns the current role can access, so each also asserts that it saw at least one `p_*` table.

**CI.** The job `e2e-roles` runs the suite in `isolated` as ten processes (`tools/server-tests.mjs`), each with `ONE_E2E_APPS_AT_ONCE=2` and `ONE_DB_PLUGIN_MAX_CONNECTIONS=2`, against a Postgres of its own started with a higher `max_connections`.

## 3. Acceptance and tests

1. With `ONE_DB_ROLES` unset, no role is created.
2. Every e2e test passes with `ONE_E2E_DB_ROLES=isolated` and with `split`. This proves the bundle inventory: a missing grant is 42501.
3. The proof tests below pass in the standard CI job.
4. `ever-one loadtest --scale 0.05 --db-roles isolated` holds spec 007's p99 budgets (reads ≤ 50 ms, writes ≤ 150 ms, fan-out ≤ 250 ms). Its report includes the peak connections per domain.
5. `ever-one plugins` shows each plugin's `core_access`.

**End-to-end tests** (`crates/server/src/e2e/roles.rs`). Each provisions its own scratch database with a random prefix and drops both afterwards. Without `DATABASE_URL`, or without a role that can create roles, it skips with a message.

**`a_plugin_role_cannot_read_another_plugins_sealed_table`**, the main proof:
1. Assemble the app in `isolated` with the default map.
2. Through the public API:
   - create a team secret, which writes a row to `p_secrets_ever.secret_values`;
   - create a webhook endpoint, which writes `p_webhooks.endpoints`.
3. On `contact`'s pool (base grants only), each of these fails with SQLSTATE **42501**:
   - `SELECT … FROM p_secrets_ever.secret_values`;
   - `UPDATE p_webhooks.endpoints SET url = 'https://attacker.test'`;
   - `SET ROLE one_app_secrets_ever`, and `SELECT set_config('role', 'one_app_secrets_ever', false)`;
   - `RESET ROLE`, followed by the same `SELECT`;
   - `SELECT payload FROM one_job`, `SELECT token_hash FROM one_sessions` and `SELECT key_hash FROM one_api_keys`;
   - `CREATE TABLE p_contact.x (i int)` and `CREATE TABLE public.x (i int)`.
4. Positive controls, so the test cannot pass because a table is missing (that would be 42P01, not 42501):
   - `secrets-ever`'s pool reads its row;
   - `webhooks`' pool reads its row;
   - `mcp`'s pool reads `one_api_keys.key_hash`;
   - `contact`'s pool runs `Access::require` and appends to the outbox and audit log;
   - `SELECT current_user` on each pool is its domain login.
5. The secrets export through the API still works.

**`no_plugin_reaches_a_sealed_table_it_does_not_own`**, the sweep:
- For every `SealedColumn` of every plugin (`composition::sealed_columns`) and every **other** domain's pool, `SELECT 1 FROM <table> LIMIT 0` fails with 42501. Privileges are checked when the statement starts, so `LIMIT 0` is enough.
- The owning plugin's pool succeeds.
- The core pool fails too: the core runtime cannot read plugin data.

**The other end-to-end tests:**

| Test | Proves |
|---|---|
| `the_runtime_cannot_rewrite_history_or_change_the_schema` | In `split`, `one_login_all` gets 42501 for `ALTER TABLE one_audit DISABLE TRIGGER one_audit_immutable`, `DROP TRIGGER`, `TRUNCATE one_audit`, `ALTER TABLE ledger_entry DISABLE TRIGGER ALL` and `DROP TABLE p_projects.projects`. Ordinary use (sign in, create a team) works. |
| `switching_back_to_off_keeps_working` | After bootstrap and `split`, an app in `off` with the legacy URL signs in, creates a team and migrates. `revert` then restores L as the owner of every object. |
| `a_bad_role_key_fails_the_boot_by_domain` | `isolated` with the wrong key fails `assemble`, and the error names a domain login. |
| `the_connection_budget_refuses_an_impossible_map` | With a small `ONE_DB_CONNECTION_BUDGET` and the default map, `assemble` refuses before it opens any domain pool, and prints C + D·m + L. |

**Integration tests** (`crates/integration-tests/tests/roles.rs`; real Postgres, scratch database):

| Test | Proves |
|---|---|
| `migrations_run_as_their_schema_owner` | After `migrate` in `split`, every table in every `p_<id>` is owned by `one_owner_<id>`, every core table by `one_owner_core`, and no `one_migrations` checksum changed. |
| `a_plugin_migration_cannot_reach_outside_its_schema` | A synthetic set for `p_rolecheck` holding `CREATE TABLE p_webhooks.evil (…)`, and one holding `ALTER TABLE one_audit …`, fail with 42501 under `apply_as`. Nothing is recorded in `one_migrations`. |
| `role_provisioning_is_idempotent` | A second reconcile issues no statements (its report is empty), and `--dry-run` issues none on a fresh database. |
| `off_mode_creates_no_roles` | `apply` without an owner, on a fresh database, leaves `pg_roles` with nothing under the prefix. |

**Unit tests** (no database):

| Where | Tests |
|---|---|
| `crates/db/src/roles.rs` | `role_names_fit_postgres_identifiers`, `every_app_role_gets_the_base`, `bundles_name_only_core_tables_and_never_truncate`, `split_is_one_domain_with_the_core`, `a_domain_map_names_each_plugin_once_and_never_core`, `scram_verifier_matches_rfc_7677` (computes the client proof and server signature in RFC 7677 §3 from the stored keys), `derived_passwords_differ_by_role_and_key` |
| `crates/server/src/config.rs` | `db_roles_default_to_off`, `role_modes_require_a_role_key`, `the_database_url_user_must_be_the_core_login` |
| `crates/server/src/composition.rs` | `every_core_table_has_a_core_grant`: tables are read from the core migrations' `CREATE TABLE`s and compared with the plan, so a new core table fails until it is granted. `no_migration_changes_roles_or_grants`: no migration SQL contains `SET ROLE`, `RESET ROLE`, `SESSION AUTHORIZATION`, `GRANT`, `REVOKE` or `OWNER TO`. |
| `crates/plugin-host/src/lib.rs` | `a_plugin_gets_its_own_resources_when_given`, `isolated_resources_without_a_pool_fail_by_name` |

## Appendix A. SQL that crosses the boundary

### A.1 Plugin into another plugin's schema

**None.** No plugin's `src/` or `migrations/` names a `p_<schema>.` other than its own, and there are no dynamic schema names. Contracts carry no connection, so cross-plugin calls run on the provider's own pool.

### A.2 Plugin into core tables

**Base: every app role, through `one_base`.**
- Resolving the active workspace: `Access::require` and `active_workspace` (`crates/tenancy`), with the fallback to the personal workspace. They read `one_sessions`, `one_memberships` and `one_workspaces` **on the plugin's own pool**.
- Reading workspaces, memberships and whether a session is live.
- Emitting, inside the plugin's own transaction: `OutboxWriter::append` (the topic sequence and the row), `enqueue_job`, and `ever_one_audit::record`.

**The bundles:**

| Bundle | What uses it |
|---|---|
| `Directory` | `accounts::get`, `workspaces::members`, and reads of names, avatars and addresses for member lists, mentions, recipients and search |
| `Identity` | Sign-in: `login::*`, `oauth_state::*`, `identities::link` and `find`, `accounts::find_or_create_by_email`, `sessions::create` and `revoke`, `workspaces::create` for the personal workspace, `rate::*` |
| `AccountSelf` | A person's own account: `accounts::update_profile` and `delete`, `sessions::list` and `revoke`, `identities::list` and `unlink`, second factors |
| `Teams` | `workspaces::*` (rename, delete, members, SSO, ownership), `custom_roles::*`, `invitations::*`, role bindings, groups, service accounts, trust rules, support grants |
| `ApiKeys` | Issuing, listing, checking and revoking API keys |
| `OAuthStates` | The round-trip state of a provider connection |
| `AuditRead` | `audit::list` |
| `Ledger` | Posting to and reading the ledger |
| `RateLimits` | `rate::hit` |
| `CredentialRead` | Who a credential stands for (spec 009) |
| `Programs` | Starting, signalling and committing durable programs (spec 023) |

### A.3 The server and tests into plugin schemas

| Path | What it does | In role modes |
|---|---|---|
| `ever-one reseal` | Updates every declared sealed column | Each plugin's columns on that plugin's pool |
| e2e direct reads and writes | Checks and sets up state in `p_*` tables | `App::inspect()` |
| Residency guard and sealed sweep | Read `information_schema` | `App::inspect()`, plus "saw at least one" |
| `loadtest` | Seeds through the API (spec 007 decision 2) and uses an admin URL only for its scratch database | `--db-roles` provisions that scratch database |

### A.4 Plugin migrations into core tables

Some plugins' tables have foreign keys to `one_accounts(id)` and `one_workspaces(id)`.
- Creating such a key needs `REFERENCES` for the owner role.
- At run time, Postgres runs the key's checks as the owner of the referenced table, and cascades as the owner of the referencing table. So app roles need nothing extra.
- No plugin migration reads, alters or triggers on a core table. Work on a core table stays in the core: an index on the job queue, for example, is a core migration.

## Appendix B. The grants

The plan in `crates/db/src/roles.rs` is the source; this is its shape.

| Role | On | Rights |
|---|---|---|
| `one_base` | `one_sessions` | `SELECT` on who, which workspace, how and until when; never `token_hash`, `ip`, `user_agent` |
| | `one_workspaces`, `one_memberships` | `SELECT` |
| | `one_accounts` | `SELECT (id, deleted_at)` |
| | `one_outbox` | `INSERT`; `SELECT (created_at)`, never `data` |
| | `one_topic_seq` | `INSERT`, `SELECT`, `UPDATE (last_seq)` |
| | `one_job` | `INSERT`; `SELECT (id, dedupe_key)`, never `payload` |
| | `one_audit` | `INSERT`, without the time of the entry, which is the database's |
| | `one_support_grants` | `SELECT` on a live grant's team, staff member, status and expiry; never the reason |
| `one_bundle_directory` | `one_accounts`, `one_emails` | `SELECT` on a person's name, avatar and dates, and on addresses |
| `one_bundle_identity` | accounts, emails, identities, sessions, session proofs, login tokens, rate limits, OAuth states | what sign-in writes |
| | `one_workspaces`, `one_memberships` | `INSERT`, for the personal workspace |
| `one_bundle_accountself` | accounts, sessions, session proofs, emails, identities, API keys, workspaces | a person's own profile, and deleting or revoking what is theirs; never a token or key hash |
| `one_bundle_teams` | workspaces, memberships, roles, invitations, role bindings, groups, federation rules, support grants, service accounts, rate limits | what managing a team writes |
| | `one_api_keys` | `SELECT (id, scopes, restrict)` |
| `one_bundle_apikeys` | `one_api_keys` | `SELECT`, `INSERT`, `UPDATE` |
| `one_bundle_oauthstates` | `one_oauth_states` | `SELECT`, `INSERT`, `DELETE` |
| `one_bundle_auditread` | `one_audit` | `SELECT` |
| `one_bundle_ledger` | the four `ledger_*` tables | `SELECT`, `INSERT`: append-only |
| `one_bundle_ratelimits` | `one_rate_limits` | `SELECT`, `INSERT`, `UPDATE` |
| `one_bundle_credentialread` | API keys, identities, workspaces, memberships | `SELECT` on who a credential stands for; never a hash |
| `one_bundle_programs` | the `one_program*` tables | `SELECT`, `INSERT`, `UPDATE`; never `DELETE` |
| `one_app_core` | every `one_*` table except `one_audit` and `one_migrations` | `SELECT`, `INSERT`, `UPDATE`, `DELETE` |
| | `one_migrations` | `SELECT` |
| every `one_owner_<id>` | `one_accounts`, `one_workspaces` | `REFERENCES (id)` |

**Accepted limits.** The roles do not close these:
- Any role can read the catalogs, so table and column names are visible.
- Any role can `LISTEN` on `one_outbox` (ids only) and send `NOTIFY` on it. The fan-out ignores an unknown id.
- Any role can take the migration advisory lock, which delays a migration but does nothing else.
- `one_base` lets every plugin read every team's memberships, because `Access::require` needs them.
- `Directory` exposes every address to the plugins that declare it.
