# Plan H60: connected accounts and importers

Spec: [spec.md](spec.md).

**Names.** This plan uses deviations D1–D4 (§12): import actions `accounts.imports.*` with permission
`accounts:import`; the provider credential is owned by `accounts` and lent to `compute` through a slot; platform
account plugins carry neutral ids. Everything else follows the spec.

## 1. Shape

```text
 console │ CLI │ REST │ MCP ──▶ action layer (ActionRegistry + Authorizer)
 ① connect ─ accounts.connect ─▶ AccountProviders slot ─▶ account-fake │ cloud-digitalocean (CloudAccount bridge)
            │                                             │ account-frontend-cloud │ account-app-platform
            │ verify + one-object probe per kind (read calls only)
            └ credential ─▶ SecretsBackends slot (H09): backend `ever` (or `openbao`), address <ws>/acc_…/_/<field>
 ② scan ──── discovery.scan / discovery.scan_due (H59) ─▶ Sources slot ─▶ AccountSource("account.<provider>")
            ─▶ AccountScans slot (filled by `accounts`) ─▶ list(kind, page) per capability, budget, back-off
            ─▶ Inventory (one probe report per kind) ─▶ H59 ingest, compare, Found page, events
 ③ adopt ─── accounts.adopt_server ─▶ invoke compute.servers.create (byo, provider_ref) ─▶ install command, or
            invoke compute.servers.ssh.set + compute.servers.bootstrap (H04) ─▶ program accounts.adopt_watch
            ─▶ TargetDirectory::link(target) ─▶ joined; H59 scans the new node at first link
 ④ import ── accounts.imports.plan ─▶ describe(item) ─▶ Importers slot ─▶ ImportPlan { flow_input, findings, unmapped }
            ─▶ invoke deploy-flow.plan (H62) │ accounts.imports.apply ─▶ invoke deploy-flow.create (H62)
```

`accounts` depends on no plugin. It meets providers in `crates/contracts/account`, `cloud` and `importer`, meets
`discovery` in `crates/contracts/discovery`, holds credentials through `crates/contracts/secrets`, and calls `compute`,
`discovery` and `deploy-flow` only through `invoke` as the person who asked.

## 2. What the plan builds on

- `crates/contracts/cloud`: `CloudProvider { sizes, regions, verify, create, get, delete }`, `Credentials::{Platform,
  Token}`, slot `Clouds`; listing is the optional `CloudInventory` with typed `CloudError`s (§4). `cloud-digitalocean`
  implements it; `provisioner-hetzner` and `provisioner-proxmox` implement the other contract (`provisioner`). H27's v2
  (`cloud_accounts`, `cloud-fake`) is not built.
- `compute` keeps a connected cloud's token sealed in `p_compute.clouds` (one per workspace and provider, AAD
  `compute:cloud:<ws>:<provider>`). H27 plans `p_compute.cloud_accounts`, also sealed in `compute`.
- `SecretsBackends` is a shared slot any plugin can read; `ever` and `openbao` answer `addresses_slots() = true`, so a
  value can live at `<workspace>/<slot>/_/<name>`.
- `Sources` keys sources by a `&'static str` kind and keeps the first registration; kind ids are dot-joined words of
  `[a-z0-9_]` (no hyphen). `discovery` sweeps every listed place every 15 minutes (`scan_period_minutes`).
- A node target "comes with its server": `compute.targets.create` refuses kind `node`; a server is created by the action
  `compute.servers.create` (§4). The SSH bootstrap is the action `compute.servers.bootstrap` (program
  `compute.servers_bootstrap`, H04); `TargetDirectory::link` tells when an agent linked.
- `crates/oauth` is a login client: code exchange with PKCE, private `access_token`, no refresh, no token kept.
- `crates/formats` holds the Compose reader (H05); the `imports` plugin (H37) and a DNS writer (H06: the `dns` contract
  only looks names up) are not built.

## 3. Data model (`p_accounts`)

| Table | Columns |
|---|---|
| `connections` | `id acc_…`, `workspace_id`, `provider` (`digitalocean`, `fake`, …), `family` (`cloud`, `platform`, `dns`), `name`, `method` (`token`, `key_pair`, `service_account`, `oauth`), `credential_backend`, `credential_fields text[]` (field names only), `external_id`, `external_name` (what `verify` answered), `kinds_readable text[]`, `kinds_missing text[]`, `state` (`pending`, `ok`, `degraded`, `revoked`, `disconnected`), `last_error`, `verified_at`, `scan_period_minutes int` (default 60), `not_before timestamptz` (a provider's `Retry-After`), `created_by`, `created_at`, `updated_at`, `disconnected_by`, `disconnected_at` |
| `budgets` | `connection_id`, `hour timestamptz`, `calls int`; key `(connection_id, hour)` |
| `server_links` | `id asl_…`, `workspace_id`, `connection_id`, `item_key` (`cloud.server:<native id>`), `native_id`, `server_id`, `target_id`, `method` (`connect`, `ssh`), `program_id`, `state` (`waiting_link`, `bootstrapping`, `joined`, `expired`, `mismatch`, `released`), `created_by`, `created_at`, `joined_at`, `released_at` |
| `imports` | `id aim_…`, `workspace_id`, `connection_id` (null for a file), `source_kind` (`account_item`, `project_file`), `item_key`, `file_name`, `file_digest`, `importer`, `plan jsonb` (importer plan + deploy plan; names, never values), `plan_hash`, `state` (`planned`, `applying`, `applied`, `failed`, `discarded`), `flow_id` (H62 `dfl_…`), `copy_values bool`, `idempotency_key`, `request_hash`, `created_by`, `created_at`, `updated_at`, `finished_at` |

Indexes: unique `connections (workspace_id, provider, external_id) where disconnected_at is null`; `connections (state,
updated_at)`; unique `server_links (connection_id, native_id) where state not in ('expired', 'released')`;
`imports (workspace_id, created_at desc)`; unique `imports (workspace_id, idempotency_key) where idempotency_key is not
null`. Retention (job `accounts.prune`, daily): `budgets` older than 48 h; `pending` connections older than 1 h are
deleted with their credential addresses; `planned` imports older than 7 days are `discarded`; finished imports kept 90
days. No column holds a credential value, a variable value or a file's content (an uploaded file is hashed, read in
memory and dropped). Ids `acc_`, `asl_`, `aim_` are registered in `ObjectResolvers`. Every write appends its event to
the outbox in the same transaction, with an audit row; topic `accounts:<workspace>`; events `accounts.connected`,
`.verified`, `.degraded`, `.revoked`, `.disconnected`, `.server_adoption_started`, `.server_adopted`,
`.server_adoption_expired`, `.server_released`, `.import_planned`, `.import_started`, `.import_applied`, `.import_failed`,
`.import_discarded` (fields `id, provider, state, at`;
never a credential field name's value, never a variable value).

## 4. Contracts

**`crates/contracts/account`** (new, T1, package `ever-one-account-api`; depends on `discovery`, `secrets`, `cloud`):

```rust
pub enum Method { Token, KeyPair, ServiceAccount, Oauth }
pub enum Family { Cloud, Platform, Dns }
pub struct Field { name: &'static str, label: &'static str, secret: bool, multiline: bool, help: &'static str }
pub struct ConnectMethod { method: Method, fields: &'static [Field], scopes: &'static str /* "read is enough; …" */ }
pub struct Credential(BTreeMap<String, SecretValue>);          // Debug prints field names only
pub struct AccountCx<'a> { workspace: WorkspaceId, connection: &'a str, credential: &'a Credential, deadline: Instant }
pub struct Verified { external_id: String, external_name: String, notes: Vec<String> }
pub struct ProviderObject { kind: String, native_id: String, name: String, state: State, facts: Map<String, Value>,
    links: Vec<ObjectLink { rel: String, kind: String, native_id: String }>, tags: Vec<String> }
pub struct ListPage { objects: Vec<ProviderObject>, next: Option<String>, calls: u32 }
pub struct Described { object: ProviderObject, details: Value, values: Option<BTreeMap<String, SecretValue>> }
pub struct RateBudget { per_hour: u32, burst: u32 }
pub enum AccountError { Unauthorized(String), Forbidden { kind: String }, RateLimited { retry_after: Option<Duration> },
    NotFound, Unsupported(String), Transient(String), Invalid(String) }
#[async_trait] pub trait AccountProvider: Send + Sync {
    fn id(&self) -> &'static str;                 // [a-z0-9_]+: `digitalocean`, `fake`
    fn source_kind(&self) -> &'static str;        // `account.<id>`
    fn title(&self) -> &'static str;   fn family(&self) -> Family;
    fn connect_methods(&self) -> Vec<ConnectMethod>;
    fn capabilities(&self) -> Vec<&'static str>;  // item kinds it lists
    fn rate_budget(&self) -> RateBudget;
    fn read_posts(&self) -> &'static [&'static str] { &[] }   // POST paths that only read (query APIs)
    async fn verify(&self, cx: &AccountCx<'_>) -> Result<Verified, AccountError>;
    async fn list(&self, cx: &AccountCx<'_>, kind: &str, page: Option<&str>) -> Result<ListPage, AccountError>;
    async fn describe(&self, cx: &AccountCx<'_>, kind: &str, native_id: &str, values: bool)
        -> Result<Described, AccountError>;       // values: Unsupported by default
}
pub struct AccountProviders;   // slot: register (first wins per id; a malformed id is refused), get, all
#[async_trait] pub trait AccountScan: Send + Sync {
    async fn places(&self, workspace: WorkspaceId, provider: &str) -> Result<Vec<SourceRef>, SourceError>;
    async fn scan(&self, workspace: WorkspaceId, provider: &str, connection: &str, request: &ScanRequest)
        -> Result<Inventory, SourceError>; }
pub struct AccountScans;       // slot: install(Arc<dyn AccountScan>); empty → SourceError::Unsupported("accounts is off")
pub struct AccountSource;      // DiscoverySource adapter: kind and title from the provider, list/scan → AccountScans,
                               // scan_period() = 60 min (D5)
pub struct CredentialLender;   // slot (D2): install(Arc<dyn Lend>); lend(workspace, connection, purpose) -> Credential
pub mod kinds;                 // the ten KindSpecs, FACTS allow-list per kind, `register(&ItemKinds)`
pub mod cloud;                 // CloudAccount: an AccountProvider over Arc<dyn CloudProvider> with inventory()
pub mod testing;               // feature `testing`: the conformance suite (§10)
```

A provider plugin registers three things at `init`: itself into `AccountProviders`, `AccountSource::new(provider,
scans)` into `Sources`, and the kinds it reports into `ItemKinds`. Registration on the provider's side avoids an init
order between `accounts` and its providers; the source answers `Unsupported` until `accounts` installs `AccountScans`.

**`crates/contracts/cloud`** (additive, module `inventory`): `CloudError` exactly as H27 decision 4 (used only by the
new methods; H27 v2 adopts it); `CloudObject` (the fields of `ProviderObject`); trait `CloudInventory { kinds(),
rate_budget(), whoami(credentials) -> CloudAccountInfo { id, name }, list(credentials, kind, page) -> InventoryPage,
describe(credentials, kind, native_id) -> Option<CloudObject> }`; `CloudProvider::inventory(&self) -> Option<&dyn
CloudInventory>` with default `None`. Existing methods and `cloud-digitalocean`'s impl compile unchanged. `Credentials`
gets no new variant here (H27 decision 6 adds `Fields`; the first key-pair cloud provider waits for it).

**`crates/contracts/importer`** (new, T1, package `ever-one-importer-api`):

```rust
pub enum ImportSource { AccountItem { provider: String, kind: String, described: Described },
                        ProjectFile { name: String, content: Vec<u8> } }   // ≤ 1 MiB, in memory only
pub struct Reads { item_kinds: Vec<(&'static str /*provider*/, &'static str /*kind*/)>, files: Vec<&'static str /*glob*/> }
pub struct ImportPlan { flow_input: Value /* H62 deploy-flow.plan input */, findings: Vec<ImportFinding>,
                        unmapped: Vec<Unmapped { feature: String, detail: String }> }
pub struct ImportFinding { code: String, level: Level, subject: String, fix: String }
pub trait Importer: Send + Sync { fn id(&self) -> &'static str; fn reads(&self) -> Reads;
    fn plan(&self, source: &ImportSource) -> Result<ImportPlan, ImportError>; }   // pure: no I/O, no clock
pub struct Importers;          // slot: register, for_item(provider, kind), for_file(name) (first match)
pub mod testing;               // golden runner: fixture → expected plan.json
```

**Fakes.** Plugin `account-fake` (feature `plugin-account-fake`; on with `{"enabled": true}` or
`ONE_ACCOUNT_FAKE=1`; never in production) registers provider `fake` (source `account.fake`, family `cloud`, every
item kind) and importer `fake` (item `fake/app.project`, file `fake-platform.json`). Fixtures in
`crates/plugins/account-fake/fixtures/<name>.json` (pages of 2 objects). `POST /v1/account-fake/script` scripts: 429
with `retry_after` for the next N calls, a revoked credential, objects added or removed, a slow call. `GET
/v1/account-fake/calls` lists each call (`op`, `kind`, `page`, `values`, `method`), which is the read-only proof.

**`crates/contracts/discovery`** (an addition to H59): `DiscoverySource::scan_period(&self) -> Option<Duration>`
(default `None`: the workspace setting); `discovery`'s sweeper uses `max(setting, scan_period)` per source kind.

**`compute`** (an addition to H27 and H04): action `compute.servers.create` over the existing create handler (input
`name`, `kind` (`byo` only through the action), `provider`, `provider_ref`, `labels`, `request_key`; answer `{ id,
target, token, install }`, the token shown once); a repeated `request_key` answers the same server without a token.
Permission `compute:manage`.

## 5. Algorithms

### 5.1 Connect and verify

`accounts.connect { provider, name?, method, fields{…} }` (fields marked `secret` are never logged, audited or echoed):

1. Provider and method must exist; every declared field present; sizes ≤ 16 KiB per field, 64 KiB in all.
2. `verify` with the in-memory `Credential` (15 s). `Unauthorized` → `422 credential_refused`, nothing written.
3. **Probes:** one `list(kind, None)` per capability kind, asking the provider for a one-object page where it can, in
   parallel by 4, 20 s in all. `Forbidden` or `Unsupported` → the kind goes to `kinds_missing`; any other error → the
   kind is readable but the answer notes `probe_failed`. All kinds missing → `422 nothing_readable`.
4. Insert the row `state = pending` (short transaction).
5. Write each field to the backend (`SecretTarget { workspace, project: None, actor, slot: Some("acc_…") }`,
   environment `_`, name = field name). The backend is the plugin setting `credential_backend` (default `ever`); boot
   refuses a backend that is not `readable()` and `addresses_slots()`.
6. One transaction: `state = ok`, `verified_at`, kinds, event `accounts.connected`, audit (field names only). A crash
   between 4 and 6 leaves a `pending` row; `accounts.prune` deletes it and its addresses after 1 h.
7. Ask `discovery` for the first scan (invoke `discovery.scan` as the person); its result is H59's `first_scan`.

`accounts.verify` repeats 2–3 with the stored credential: `ok`, `degraded` (a kind lost), `revoked` (`Unauthorized`).
A scheduled `accounts.verify_all` runs nightly. `revoked` stops scans (the source lists the place `online: false`) and
notifies the connection's creator through `notify.requested`.

**OAuth** (`method = oauth`, plan phase 8): `crates/oauth` gains `authorize_url(state, verifier)`, `exchange(code,
verifier) -> TokenSet { access, refresh, expires_at, scope }` and `refresh(refresh) -> TokenSet` (additive; the login
path is unchanged). `accounts.oauth.start` stores the single-use state and the PKCE verifier sealed in
`p_accounts.oauth_states` (10 min); the callback route exchanges, then continues at step 2 with fields `access_token`,
`refresh_token`, `expires_at`. A call that answers `Unauthorized` refreshes once and retries.

### 5.2 Scan: listing, paging, rate limits

`AccountScan::scan(workspace, provider, connection, request)` (called by `discovery` outside any transaction):

1. Load the connection (workspace-checked; not `ok` or `degraded` → `SourceError::Offline`). `not_before` in the future
   → `Offline("rate limited until …")`.
2. Open the credential from the backend (in memory for this scan only).
3. For each readable kind in `request.probes` (all when empty), sequentially: `list(kind, page)` until `next` is `None`,
   5,000 objects in all (H59's cap: then `truncated`), 90 s for the whole scan, 15 s per call.
4. **Budget:** before each call, `budgets.calls` for the current hour + the call ≤ `rate_budget.per_hour / 2` (H27
   decision 25's rule); over it, the kind stops with report `skipped` (`budget`). `RateLimited { retry_after }`: wait
   when `retry_after ≤ 10 s` and time is left, once per kind; otherwise the kind ends `timed_out`, and
   `not_before = now + retry_after` (capped at 1 h). `Transient` retries twice with 1 s and 4 s back-off.
5. `Unauthorized` anywhere → the connection turns `revoked` (own short transaction, event), the scan answers
   `SourceError::Refused`.
6. Each kind becomes one probe report (`ok`, `skipped`, `failed`, `timed_out`), so a kind that failed never makes its
   items `gone` (H59 decision 17). Objects map to items (§5.3); `Inventory::assemble`; discovery validates and ingests.

The places of a provider (`AccountScan::places`) are the workspace's connections of that provider that are not
`disconnected`: `id` = `acc_…`, `name`, `online` = `state in (ok, degraded)` and `not_before` passed, `detail` = the
external account name. `scan_period()` is 60 minutes (spec decision 5); a person can scan on demand (H59's 10 s rule).

### 5.3 Item mapping per kind

Key `<kind>:<native_id>`; name = the provider's name (cut to 200 characters); facts pass through `kinds::FACTS[kind]`,
an allow-list (anything else is dropped before an item exists, so a field such as a database's connection string can
never be stored even if a provider forgets to drop it); tags are kept as text, a tag whose key looks like a secret
(`secrets::looks`) is cut to its key. `adoptable` is false for every account kind: adoption here is "Adopt server",
"Import" or "Attach", offered by `accounts` (§7), not H59's `discovery.adopt`.

| Kind | Facts (allow-list) | Links | Action offered |
|---|---|---|---|
| `cloud.server` | `region`, `zone`, `size`, `vcpus`, `memory_mib`, `disk_gb`, `arch`, `image`, `ipv4`, `ipv6`, `private_ipv4`, `status`, `created_at`, `monthly_estimate`, `estimate_basis`, `one_node` (set by `accounts` when joined) | `mounts` → volume, `secured_by` → firewall | Adopt server |
| `cloud.sandbox` | `status`, `size`, `health`, `access`, `snapshot_available` | — | — |
| `cloud.snapshot` | `source_kind`, `source_id`, `region` or `regions`, `created_at`, `expires_at`, `status`, `arch`, `size_bytes`, `size_gb` or `size_gib`, `min_disk_gb` | — | Read only |
| `cloud.volume` | `region`, `size_gb`, `filesystem`, `attached` | — | — |
| `cloud.address` | `ip`, `family`, `region`, `assigned` | `routes_to` → server | — |
| `cloud.firewall` | `inbound` (port, protocol, source count), `outbound_rules`, `applies_to_count` | — | — |
| `cloud.balancer` | `region`, `ip`, `forwarding` (ports, protocols), `health_path`, `targets_count` | `routes_to` → server | — |
| `cloud.database` | `engine`, `version`, `size`, `nodes`, `region`, `status`, `standby` | — | — |
| `cloud.bucket` | `region`, `created_at`, `versioning`, `public` | — | — |
| `cloud.cluster` | `version`, `region`, `pools` (count, size), `api_host`, `ha` | — | Attach (H07) |
| `dns.zone` | `name`, `records`, `name_servers`, `ttl` | — | Import zone (H06) |
| `app.project` | `repository` (`host:owner/name`), `branch`, `root`, `framework`, `build`, `start`, `output_dir`, `runtime`, `variables` (names with `secret_like`), `domains`, `last_deploy` (`state`, `at`, `commit`) | — | Import |

`monthly_estimate` comes from the provider's own price in the list answer (`estimate_basis: provider_list`) until
H27's catalogue exists (`estimate_basis: catalogue`); never from invoices (Q-H60-4).

### 5.4 Adopt a server

`accounts.adopt_server { item | { connection, native_id }, name?, method: connect | ssh, ssh?: { user, port, host?,
private_key } }` (permission `accounts:connect`; the compute actions check `compute:manage` themselves):

1. `describe(cloud.server, native_id)` fresh: it must exist and have a public address for `ssh`.
2. A live `server_links` row for `(connection, native_id)` → `409 already_adopted` with that row.
3. Invoke `compute.servers.create { name (default the provider's name, made DNS-safe), kind: byo, provider,
   provider_ref: native_id, labels { one.ever.co/account: acc_…, one.ever.co/provider-ref: … }, request_key:
   "acc_…:adopt:<native_id>" }`.
4. One transaction: `server_links` row, event `accounts.server_adoption_started`, audit; start program
   `accounts.adopt_watch` (subject `asl_…`).
5. `connect`: the answer carries `install` once (never stored). `ssh`: invoke `compute.servers.ssh.set { server, host
   (default the item's `ipv4`), port, user, private_key }` (the key is sealed by `compute`), then
   `compute.servers.bootstrap { server }`; the program id goes on the row (`bootstrapping`).
6. **`accounts.adopt_watch`** labels: `wait` (every 15 s: `TargetDirectory::link(target)`; for `ssh` it also reads the
   bootstrap program's end through `Starter::get`; deadline 24 h for `connect`, the bootstrap's own for `ssh`) →
   `join` (row `joined`, `target_id`, event `accounts.server_adopted`; invoke `discovery.scan` of the account source so
   the item carries `one_node`) │ `expire` (row `expired`, event; the server row stays for the person to remove).
7. When an addition to H04 brings `cloud.instance_id` into the node's facts, `compute` compares it with `provider_ref`
   at link and emits `compute.server_ref_mismatch`; `accounts` consumes it and sets `mismatch` (a command pasted on
   another machine).

The server is kind `byo` until H27 is built: `compute` never calls a provider for a `byo` server, so destroy makes zero
provider calls (A-H60-4). With H27, step 3 sends `kind: cloud, provisioning: adopted, account: <lent credential>` and
H27 decision 24 keeps the typed-name rule.

### 5.5 The importer's plan and apply

`accounts.imports.plan { item | file { name, content_base64 } , overrides? { project, environment, resource, target,
ref } }` (permission `accounts:read`):

1. Resolve: an item → its connection (workspace-checked) → `describe(app.project, id, values: false)`; a file → decoded
   in memory (≤ 1 MiB), `file_digest` = SHA-256.
2. `Importers::for_item(provider, kind)` or `for_file(name)`; none → `422 no_importer`.
3. `importer.plan(source)` → `ImportPlan`. The importer maps: repository, branch → `ref`, root, framework → nothing
   (H62 detects it again and the plan shows both), build / start / output / runtime → H62 overrides, variable names →
   `variables[] { name, value_source: given, required: true }` (or `default` when the platform marks a default),
   domains → `domain: generated` plus a `domain.move` finding per custom host, platform features with no equivalent →
   `unmapped` (scheduled functions, edge rewrites, image transforms, and so on, each with a docs link).
4. Apply `overrides`; when the action `deploy-flow.plan` is registered, invoke it as the person with `flow_input`
   (H62 runs its detection and pre-flight checks); its answer is the deploy plan. Without it, the deploy plan is
   `null` and the finding `deploy_flow.unavailable` (info) says that import needs the Git deploy flow.
5. Store the row `planned` with `plan_hash` = SHA-256 of the canonical JSON of `{ flow_input, deploy plan_hash }`.
   Answer: source facts, `flow_input`, findings by level, `unmapped`, the deploy plan, `not_done` (the fixed list:
   delete or pause at the source, move a domain, copy data), `values_copyable` (the provider answers `describe` with
   values).

`accounts.imports.apply { import, plan_hash, values?: { NAME: value }, copy_values: bool }` with an `Idempotency-Key`
(REST header → `idempotency_key`; same key and body → the stored answer; another body → `409`):

1. Re-describe and re-plan; another hash → `409 plan_changed` with the new plan. A blocker left (a required variable
   with no value, no generator, no copy) → `422` with the findings.
2. Values: the given ones, then, when `copy_values`, `describe(values: true)`; values exist only in this call's memory
   and go into `deploy-flow.create`'s `variables[].value`, which H62 seals and hands to H09.
3. Invoke `deploy-flow.create { …flow_input, plan_hash: <deploy plan_hash>, idempotency_key: "aim_…" }` → `{ flow }`.
4. Row `applying`, `flow_id`, event `accounts.import_started`; then `.import_applied` or `.import_failed` when the
   consumer `accounts.imports` sees `deploy-flow.succeeded|failed` for that flow.

The source account sees `describe` calls only; nothing is paused, deleted or moved there (spec decision 9).

### 5.6 Disconnect

`accounts.disconnect { connection }` (destructive): one transaction sets `disconnected`, event, audit; then each field
address is deleted from the backend (all versions: §11, H09); a failed delete is retried by `accounts.prune`. The source
lists the place no more, so `discovery` stops scheduling it after three "no such place" answers (H59 sweeper). Items,
`server_links` and imports stay; joined nodes and imported apps keep working.

## 6. What H60 needs from other specs

| Need | Spec | Stand-in |
|---|---|---|
| Discovery contract, `Sources`, `ItemKinds`, ingest, compare, Found data | H59 phases 1–2 | — |
| A per-source scan period | H59 | `DiscoverySource::scan_period` (phase 1, additive) |
| Found page and its item-action region | H59 phase 5 | `accounts` lists items of its sources on its own account page (phase 6) |
| Credentials at a slot address in a backend | H09 phases 1–6 | — |
| Delete removes every version of an address | H09 | phase 2 test; fix in `secrets-ever` if versions stay |
| Cloud listing | H27 v2 | `CloudInventory` + `CloudError` added here (phase 1), shaped as H27 decisions 3–4 |
| Several accounts per provider; one credential for H27 and H60 | H27 decision 6 | `accounts` owns credentials; `CredentialLender` (D2) |
| Server create as an action; adopt as `provisioning = adopted` | H27 decision 26 | `compute.servers.create` (byo) action (phase 4) |
| SSH bootstrap, enrollment, link | H04 phase 2 | — |
| Instance id in node facts | an addition to H04 (§11) | joined by construction (`request_key`, `provider_ref`) |
| Durable programs, `ProgramHarness` | H02 | — |
| Git deploy flow plan and create | H62 phases 3–4 | plan without the deploy preview; apply `503 deploy_flow.unavailable`; tests use a recording stand-in action |
| Mapping profiles, format readers | H37 phase 1, H48 | importers are code in their plugins; `crates/formats::profile` when H37 builds it |
| Import history in the `imports` plugin | H37 phase 2 | imports live in `p_accounts.imports` (D1) |
| DNS writer for a zone import | H06 | `dns.zone` listed read-only; "Import zone" hidden |
| Cluster attach | H07 | — (phase 9) |
| OAuth token exchange and refresh | `crates/oauth` | token methods first; OAuth in phase 8 |
| MCP tools from actions | mcp plugin | — |

## 7. Console (`packages/plugins/accounts`)

Spec 046 conventions: `StatusChip` for states (connection state through `tone` and `label`), `DataTable`,
`EmptyState` with a first action, `ProblemState`, `PlanPreview`, `CopyAsCli`, `CodeView` with copy, `ConfirmByName`
for disconnect, `FileDrop`; sheets fill a phone, 44 px targets, the primary button in a bottom bar under 640 px. The
plugin calls REST only. Nav item "Connected accounts" in the team section `infrastructure`, route `/accounts`.

1. **Connect an account.** `/accounts`: table (name, provider, family, state, last scan, items, "Found"); empty state
   "Connect an account: One lists what it holds and changes nothing there" with the button. The dialog: (a) pick a
   provider, cards grouped Cloud, Platform, DNS (`account-fake` only in development); (b) the method's fields as tabs
   when there are several, secret fields password-style with "paste from file" for JSON keys, the scopes text of the
   method, a line "One only reads with this credential"; (c) "Verify and connect" → progress ("Checking the
   credential", "Probing what it can read") → result: the external account's name, readable kinds as chips, missing
   kinds with the scope each needs; "See what it holds" opens the Found page. Errors: refused credential (field
   highlighted), nothing readable, provider unreachable (`ProblemState`, Retry).
2. **The account on the Found page.** H59's page at `/discovery/account.<provider>/<acc_…>` renders the items (account
   kinds group as "Servers and machines", "Data", "Network", "Zones", "Projects"). `accounts` adds, through the regions
   H59's console gains (§11): a header card (provider, state, last verified, "Scan now", "Verify", "Disconnect"), the
   banner "Read-only: nothing at the provider was changed", and item actions: "Adopt" on a `cloud.server` without
   `one_node`, "Import" on an `app.project`, a "Node: <name>" chip on a joined server. **Adopt sheet:** tabs "Paste a
   command" (confirm → the command in `CodeView` with copy, then "Waiting for the agent…" live on `accounts:<ws>`) and
   "Over SSH" (host prefilled, user, port, key by file or paste; then the bootstrap's progress with a link to the
   operation); footer "Removing this node later never deletes the server at the provider".
3. **The import plan.** `/accounts/imports/:id`, also opened as a sheet from "Import", and `/accounts/imports/new`
   for a project file (`FileDrop` or paste). Sections: the source (project, repository, branch, framework, last
   deploy); "What One will create" (`PlanPreview` of the deploy plan's operations, or the H62-unavailable note);
   variables (name, needs a value / has a default / can be copied, a value input, Generate); "Copy values from the
   platform" (off; the text says the values go straight to secrets and are never shown); domains to move with the
   records to change ("One never moves a domain by itself"); "No equivalent here" (unmapped, with docs links); "Will not
   do". "Import and deploy" is disabled while a blocker is listed; it sends `plan_hash` and an `Idempotency-Key` made
   once per screen. After apply: the state chip and a link to H62's follow page `/deploy/flows/:id`.

## 8. CLI and MCP

`ever-one accounts providers|list|get <acc>|verify <acc>|scan <acc>|disconnect <acc> [--yes]`; `ever-one accounts
connect <provider> [--name N] [--method M] [--field NAME=-]…` (each `-` reads one value from stdin, never echoed; a
token method takes `--token-stdin`); `ever-one accounts adopt <item> [--ssh USER@HOST[:PORT] --key FILE] [--no-wait]`
(prints the install command once, then follows); `ever-one import project <item|FILE> [--project P] [--env E]
[--var NAME=-]… [--copy-values] [--plan] [--yes] [--key K] [--json]` (`--plan` writes nothing but the plan row; exit 0
applied, 1 blockers, 2 failure). When H37's `ever-one import` group exists, `project` is a subcommand of it. **MCP:**
the actions are the tools (`accounts__connect`, `accounts__list`, `accounts__adopt_server`, `accounts__imports__plan`,
`accounts__imports__apply`, …); `connect` and `apply` are destructive-class for the assistant's confirmation; secret
fields are marked in the input schema so no surface logs them.

## 9. Phases

| Phase | Content | Needs |
|---|---|---|
| 1 | seams: `account`, `importer`, `cloud::inventory`, `DiscoverySource::scan_period`, `account-fake` with fixtures and call log, conformance kit | existing code only |
| 2 | plugin `accounts`: connections, credentials in the backend, verify and probes, scan with paging and budget, kinds, REST and actions, events, prune, verify_all | phase 1 |
| 3 | `cloud-digitalocean` inventory (eight kinds) with recorded answers; the `CloudAccount` bridge; conformance on it | phase 2 |
| 4 | adopt a server: `compute.servers.create` action, `server_links`, `accounts.adopt_server`, `accounts.adopt_watch` | phase 2; H04 phase 2 |
| 5 | imports: `p_accounts.imports`, plan, apply, copy values, findings, the `fake` importer on items and files | phase 2; apply e2e: H62 phase 4 |
| 6 | surfaces: console, CLI, MCP parity, docs `docs/platform/connected-accounts.md` | phases 4 and 5; H59 phase 5 for the Found regions |
| 7 | platform accounts: `account-frontend-cloud`, `account-app-platform` (provider + importer each) | phase 5 |
| 8 | OAuth connections (`crates/oauth` additive), `CredentialLender` for `compute` | phase 2; H27 phase 1 for the lender's user |
| 9 | engines as they are built: H27 providers' inventory, `cloud.cluster` attach (H07), `dns.zone` import (H06), H37 source kinds | H27, H06, H37 |

## 10. Tests

- **Fixtures:** `account-fake` fixtures `small` (one of each kind), `paged` (7 servers, pages of 2), `sentinel` (a
  database whose provider answer carries a password `SENTINEL-H60-…` in a `connection` field, a project with a
  variable value carrying it), `churn-a` / `churn-b` (one server added, one removed). Recorded answers for each real
  provider under `crates/plugins/<provider>/tests/recorded/` served by an in-process stand-in that records every
  request (method, path, query, body).
- **Phase 1:** the conformance kit (`account::testing::run`): verify; paging reaches every object exactly once; a
  scripted 429 with `retry_after` is honoured (control: without the script, no wait); a revoked credential gives
  `Unauthorized`; every recorded request is a GET or one of `read_posts()` with a query body (control: the kit fails a
  provider double that sends one DELETE). Kinds: a fact outside the allow-list is dropped (control: an allowed fact
  stays). `AccountSource` answers `Unsupported` before `AccountScans` is installed.
- **Phase 2 (real Postgres):** connect stores no value outside the backend: A-H60-2's sweep over every schema, outbox
  payloads, audit rows and the captured `tracing` output (every field, full depth) finds no sentinel (control: the
  connection id and the field name `token` are found); a refused credential writes no row (control: an accepted one
  does); scan → Found data with `found` for all items on the first scan, then `churn-b` gives one `found` and, after two
  scans, one `gone` (A-H60-3; control: a kind whose list failed keeps its items); budget stop at half the hourly rate
  (control: under it the kind completes); tenancy 404s; `pending` rows pruned after 1 h (control: 59 min stays).
- **Phase 3:** A-H60-1 on the provider's stand-in; the database sentinel never leaves the provider adapter (control: the
  database's name is stored).
- **Phase 4:** A-H60-4: connect path (enrol with the token through `e2e::link`'s agent) and SSH path (the sandbox
  bootstrap of H04, or its scripted SSH provider) both end `joined`; destroy of the server makes zero calls to
  `account-fake` and to the cloud stand-in (control: a `kind: cloud` server's destroy calls delete once); a second adopt
  → 409; crash at each `adopt_watch` label with `ProgramHarness` ends with one link.
- **Phase 5:** A-H60-5 golden: the `fake` importer's plan equals `fixtures/imports/fake-project.plan.json`; apply
  invokes the recording `deploy-flow.create` stand-in with exactly `flow_input` and the given values; `account-fake`'s
  call log shows no `describe(values: true)` without `copy_values` (control: with it, one such call) and no write call;
  the sentinel value appears in no table, event or audit row after a copy (control: the variable's name does); `409
  plan_changed` after the fixture changes; one key twice → one import. With H62 phase 4: the full flow on `vcs-fake` and
  `workload-fake` ends with the app deployed.
- **Phase 6:** surface parity (REST, CLI, MCP give equal rows, ids and times aside); console e2e at 1470×695 and
  390×844, light and dark, axe and keyboard; A-H60-6: disconnect deletes the backend addresses (control: present
  before), leaves the joined node linked and the imported app running.
- **A-H60-7:** `cargo build -p ever-one-server --no-default-features --features <default set minus the H60 plugins>`
  is green and `cargo tree` lists none of `accounts`, `account-*` (control: with the features on, they are listed).

## 11. Additions to other specs (additive)

| Spec | Addition | Built in |
|---|---|---|
| H59 | `DiscoverySource::scan_period` (default `None`) used by the sweeper; account kinds are registered by provider plugins; console regions `foundHeaders` (per source kind) and `foundItemActions` (per item kind) so `accounts` adds its buttons; groups for `cloud.*`, `dns.*`, `app.*` | H60 phase 1; H59 phase 5 or H60 phase 6 |
| H27 | `CloudError` and `CloudInventory` arrive early (phase 1) in H27's shape; decision 6: a cloud account names an `accounts` connection (`account: acc_…`) and borrows its credential through `CredentialLender` instead of sealing a copy, while `p_compute.clouds` keeps working; decision 26 is started from a `cloud.server` item (`provisioning: adopted`); `compute.servers.create` is an action | H60 phases 1, 4, 8; H27 |
| H04 | The node agent also reads the provider's instance id into facts (`cloud.instance_id`); `compute` compares it with `provider_ref` at link and emits `compute.server_ref_mismatch` | H04 phase 3 or later |
| H09 | A credential field of `accounts` is a slot address `<ws>/acc_…/_/<field>` in the configured backend; `delete` of a slot address removes its kept versions too | H60 phase 2 |
| H37 | The `imports` plugin, when built, offers sources `account_item` and `project_file` through the `Importers` slot (`imports.plan_from_item` calls the same importer); `crates/formats::profile` serves importer mapping rules | H37 phase 2 |
| H62 | `deploy-flow.plan|create` are called by `accounts` through `invoke` with an importer's `flow_input`; H62 keeps the input shape stable (`version: 1`) and accepts `variables[].value` for given values | H62 phase 3–4 |
| H06 | A `dns.zone` item is imported by registering the zone with H06's DNS provider for the same account (credential lent by `CredentialLender`) after the plan | H06 |
| H07 | A `cloud.cluster` item's "Attach" opens H07's attach with the cluster address; the kubeconfig the provider returns goes straight to H07's sealed column | H07 (phase 9 here) |
| `crates/oauth` | `authorize_url`, `exchange`, `refresh` (additive) for connections that keep a token | H60 phase 8 |

## 12. Deviations proposed

| # | Spec text | Problem in the code | Proposal |
|---|---|---|---|
| D1 | Decision 10: actions `imports.plan_from_item`, `imports.apply` owned by H37's `imports` plugin; permission `imports:write` | `imports` does not exist; the host accepts actions and tokens only under the plugin's id or a declared prefix, and refuses a prefix that equals another plugin's id, so `accounts` cannot declare `imports`. | Actions `accounts.imports.plan|apply|get|list`, permission `accounts:import`, MCP `accounts__imports__*`. H37's plugin later offers the same sources through the `Importers` slot (§11). |
| D2 | Decision 3 (credentials in H09) with decision 6 (one credential for H27 and H60) | H27 decision 6 seals cloud credentials in `p_compute.cloud_accounts`; two owners of one credential would drift. | `accounts` owns every provider credential (H09 backend). Slot `CredentialLender` in `crates/contracts/account` lends it to `compute` for a `cloud_accounts` row that names `account: acc_…`; `compute` never stores a copy of such a credential. |
| D3 | Decision 11: "one frontend cloud and one app platform" as `account-<name>` plugins | The naming rule forbids another hosting product's name in identifiers, docs and copy. | Neutral ids `account-frontend-cloud` and `account-app-platform` (sources `account.frontend_cloud`, `account.app_platform`); the display name and API address are plugin settings. |
| D4 | Decision 7: "adopting a server = H27 decision 26" | `compute` has no `provisioning` column (H27). | Without H27: `compute.servers.create` (kind `byo`, `provider`, `provider_ref`), which never calls the provider; H27 moves it to `kind: cloud, provisioning: adopted`. |
| D5 | Decision 5: scan period 1 hour per account | H59's sweeper has one period per workspace (15 min). | `DiscoverySource::scan_period` (additive); the sweeper takes the longer of the two. |
| D6 | §7.3: the import's source shows the last deploy; under 640 px the primary button sits in a bottom bar | The plan carries no last deploy. An `app.project` item keeps `last_deploy` as a fact, but the importers map a project to the deploy flow's input, which has no such field, and a project file has none. "Import and deploy" sits after the plan, in the page's flow, on a phone too. | Deferred: the last deploy once the plan's `source` carries it (an additive field that both importers fill); the bottom bar with a later pass over the console's sheets on a phone. |
