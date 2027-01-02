# Spec H09: Configuration and secrets — scoped variables, references, generated values, secrets by reference

**Parents:** [H01](../022-resource-model/spec.md) (decision 14: references resolve at release time; decision 15:
releases hold secret references, never values), [H04](../025-node-agent/spec.md) (decision 12: secrets just in time,
memory or tmpfs only), [target architecture](../hosting/01-target-architecture.md) §2 principle 7.

---

## 1. What this adds

A Zero project's secrets are names per project (or team) and environment, injected into its runs and sites. A hosted app
needs more: plain configuration next to secrets, shared values, references to a database's URL, generated passwords,
build-time values, files, `.env` import, values kept in an external secret manager, and a clear answer to "this changed,
what must be redeployed". H09 grows the existing `secrets` plugin into the owner of all of it.

| Piece | Where |
|---|---|
| **Variables** of six kinds (plain, secret, reference, generated, external, file) at four scopes (workspace → project → environment → resource) | `crates/plugins/secrets`, new tables in `p_secrets` |
| **Outputs** a resource kind exposes (`internal_url`, `url`, `password`, …) and references to them | `crates/contracts/resources` (`KindRegistration.outputs`) + resolver in `secrets` |
| **The config resolver**: one function every consumer uses (H01 releases, H11 builds, H05/H07 delivery) | slot `ConfigResolver` in `crates/contracts/secrets` (module `config`) |
| **Secret versions** so a release pins exact values and a rollback restores them | `secrets-ever`: `secret_versions` |
| **External references** to keys that live in a secret manager, resolved only at deploy | `SecretsBackend::resolve_ref` (default `Unsupported`); implemented by `secrets-openbao`, `secrets-doppler`; new reference providers `secrets-aws`, `secrets-gcp`, `secrets-azure`, `secrets-infisical` |
| **Predefined `EVER_ONE_*` variables**, build-time vs runtime phases, file mounts, `.env` import/export | `secrets` + agents |
| **Drift and rotation**: "configuration changed" per resource, redeploy-on-change policy, external version polling, generated-value rotation | `secrets` + H10 |
| **The redactor** builds and log shippers use | `crates/contracts/secrets::redact` |

## 2. User scenarios

1. **An app and its database (P1).** Resource `web` gets `DATABASE_URL = ${{ db.url }}`; `db` is a database (H14)
   whose `url` output is secret, so `DATABASE_URL` is secret too. The release stores a reference; the agent receives
   the value just in time. *Test:* the release row and every event hold `secret_ref`, never the value (planted-value
   scan); the container sees the value.
2. **A shared variable (P1).** `SENTRY_DSN` at project scope is referenced by `web`, `worker` and `cron`. Changing it
   marks all three "configuration changed"; with policy `redeploy` on `staging` they redeploy without a build.
   *Test:* drift condition on exactly the three; zero builds started.
3. **Build-time values (P1).** `NEXT_PUBLIC_API_URL` (plain, phase `build`) reaches the build as an argument;
   `NPM_TOKEN` (secret, phase `build`) reaches it only as a BuildKit secret. *Test:* image history and every layer
   are scanned for the token value (a deliberately leaking Dockerfile is the control).
4. **A key in OpenBao (P1).** `STRIPE_KEY = ${{ ext:acme-bao/kv/shop/prod#stripe_key }}` through a binding of
   `secrets-openbao` assigned to the project's `production`. The value is read at deploy; a new KV version marks the
   resource drifted within 15 minutes. *Test:* OpenBao dev container; version bump → condition.
5. **Import a `.env` (P1).** Pasting 40 lines previews 37 creates, 2 updates, 1 conflict (a name that is a secret
   elsewhere); names like `*_TOKEN` default to secret. *Test:* parser fixtures (quotes, multi-line, `export`,
   comments, `${VAR}` kept literal).
6. **A generated password (P2).** A catalog template asks for `ADMIN_PASSWORD` generated (32 characters); it is made
   once, never shown again, and `rotate` (typed name to confirm) makes a new one and redeploys. *Test:* two releases
   keep the same value until rotation.
7. **A config file (P2).** `nginx.conf` (plain file variable) at `/etc/nginx/conf.d/app.conf`, mode 0444; a secret
   `credentials.json` mounted from tmpfs. *Test:* node sandbox: file present, secret file never on the node's disk.
8. **Two apps wired across projects (P2).** A storefront's `web` reads `SHOP_API_BASE = ${{ project:acme-shop/api.internal_url }}`
   and gets the `dev` URL in `dev` and the `production` URL in `production`. *Test:* resolution per environment
   name; a secret output across projects is refused.

## 3. Decisions

### 3.1 Ownership

1. **The `secrets` plugin owns every variable** (one owner for names, selection and resolution); values of secrets
   stay in backends (`secrets-ever` default), plain values are sealed at rest in `p_secrets` with `Sealer`
   (row-bound AAD) as defence in depth. No new plugin: plugins may not depend on each other and the selection order
   lives here.
2. **The Zero path is unchanged:** Zero projects keep project/team secrets, R45 precedence, `ever.yml`
   `secrets.provider` Git-first, `SecretsDirectory` injection into runs and sites. Existing values are mirrored as
   variables (decision 4) without moving: a hosting resource inside a Zero project sees them through the same model.

### 3.2 Variables

3. **Kinds:** `plain` (value readable by `secrets:read`), `secret` (write-only, R80), `reference` (an expression,
   decision 9), `generated` (decision 14, stored as a secret), `external` (a key in a bound secret manager, decision
   19), `file` (decision 17; plain or secret content). `p_secrets.variables (id var_…, workspace_id, scope, project_id,
   environment_id, environment_name, resource_id, name, kind, value_sealed, backend, external jsonb, expression,
   generator jsonb, phase, inherit, file jsonb, multiline, literal, required, description, position, version,
   created_by, updated_by, created_at, updated_at, deleted_at)`.
4. **Scopes:** `workspace` and `project` (optionally narrowed to an environment **name**, e.g. every `production`),
   `environment` (one environment row of a project), `resource`. Existing team secrets become workspace-scope and
   project secrets project-scope `secret` variables with `environment_name`, pointing at their existing backend
   address (a backfill of rows only; `SecretTarget` gains an optional `slot` used for new variables:
   `scope_key` `<workspace>/var_<id>`).
5. **What a resource gets** (its resolved configuration), highest first: resource scope → environment scope →
   project (environment name) → project → workspace (environment name) → workspace. **Environment- and resource-scope
   variables are injected automatically; workspace- and project-scope variables are shared values, injected only when
   referenced (`${{ project.KEY }}`) or marked `inherit: true`.** Explicit beats silent inheritance; the console shows
   each value's source. Zero runs and sites keep R45 (decision 2).
6. **Names** for hosting variables: `^[A-Za-z_][A-Za-z0-9_]{0,127}$` (lower case allowed, as many runtimes need), never
   `ONE_*`, `EVER_ONE_*`, `EVER_AUTH_*` (the existing reserved prefixes); Zero secrets keep `valid_secret_name`.
   Unique per scope (409). Limits: value ≤ 64 KiB (`MAX_VALUE_BYTES`), 500 variables per scope, 1,000 resolved per
   process, 1 MiB resolved environment per process (a release over it is refused with the largest names listed).
7. **Flags:** `phase` (`runtime` default, `build`, `both`), `multiline`, `literal` (no `${{ }}` expansion), `required`
   (a release with a required variable unresolved is refused, naming it), `description`, `position` (the console's
   order). Preview values are simply variables of the `preview` environment (H01 decision 6); H12 adds per-ref values. A
   resource of one environment never resolves a value scoped to another environment (so a preview can never select a
   production secret, including through a reference).

### 3.3 References and outputs

8. **Outputs** are declared by kinds (`KindRegistration.outputs: [{ name, secret }]`, an additive H01 contract field).
   `app`, `static`, `stack` (per routed process): `host`, `url`, `internal_host` (`<resource>.<env>.internal`, H05/H26),
   `internal_url`, `port` (an app's are its primary process's, H05 decision 5a, and it has none of the three without
   one). `database` (H14): `host`, `port`, `database`, `user`, `password`†, `url`†, `url_pooled`†,
   and one `<role>_url`† per declared role (Ever Ops' `owner`, `app`, `worker`, `ro`).
   † = secret.
9. **Syntax:** `${{ <scope>.<NAME> }}` with scope `workspace`, `project`, `environment`, `self`; `${{ <resource>.<output> }}`
   for a resource of the same environment; `${{ project:<slug>/<resource>.<output> }}` across projects;
   `${{ ext:<binding>/<path>#<key> }}` for external keys. Values may mix text and expressions
   (`postgres://${{ db.user }}@…`). A hand-written linear-time parser (no backtracking regex), depth ≤ 8, cycles
   refused with the cycle printed. Unknown names fail the release, never expand to empty.
10. **Secrecy propagates:** a value containing any secret expression is secret; it is never shown and is delivered
    as a secret.
11. **Across projects** only non-secret outputs resolve, only when the caller has `resources:read` on the target
    project, and always to the environment **of the same name** (dev → dev, `production` → `production`; missing →
    refused). This is the per-environment service discovery that apps calling each other need.
12. **Resolution happens at release time** (H01 decision 14) through the `ConfigResolver` slot:
    `resolve(resource, environment, phase) → ResolvedConfig { env: [EnvVar { name, value | secret_ref }], files[],
    config_hash, sources[] }`. A `secret_ref` names `(backend, address, version)`, never a value. H01's release stores
    the snapshot and `config_hash`; H11 asks for phase `build`.

### 3.4 Predefined and generated values

13. **Predefined variables** (reserved prefix `EVER_ONE_`, injected unless `predefined: false` on the resource):
    runtime `EVER_ONE_PROJECT`, `EVER_ONE_ENVIRONMENT`, `EVER_ONE_RESOURCE`, `EVER_ONE_PROCESS`, `EVER_ONE_RELEASE`,
    `EVER_ONE_DEPLOYMENT`, `EVER_ONE_GIT_SHA`, `EVER_ONE_GIT_REF`, `EVER_ONE_URL`, `EVER_ONE_HOST`,
    `EVER_ONE_INTERNAL_HOST`, and on previews `EVER_ONE_PREVIEW_REF`, `EVER_ONE_PULL_REQUEST`; `PORT` = the first HTTP
    port unless the user sets `PORT`. Build: `EVER_ONE_GIT_SHA`, `EVER_ONE_GIT_REF`, `EVER_ONE_BUILD`.
14. **Generators:** `password { length 8–128 (32), charset alnum|ascii-printable|hex }`, `hex { bytes (32) }`, `base64 {
    bytes (32), url_safe }`, `uuid`, `ulid`, `keypair { ed25519 | p256 | rsa-2048 | rsa-4096 }` (private part the
    variable, public part a sibling `<NAME>_PUBLIC` plain variable), `htpasswd { user }` (bcrypt), `username { prefix,
    length, lowercase (false; H22's `username.lowercase` for services that refuse capitals) }`, `jwt { secret:
    <generated variable>, claims, alg: HS256 }` (signed tokens some services expect next to their secret). Values come
    from the OS CSPRNG (`getrandom`), are made **once** at creation and stored as secrets; nothing regenerates them
    implicitly. `variables.rotate` (typed name to confirm, audited) makes a new value, which then follows decision 23.
    H22 templates use the same generators.

### 3.5 Phases, files, delivery

15. **Build vs runtime:** `phase: build|both` plain values become build arguments; `phase: build|both` secrets become
    BuildKit secrets only, never arguments or files in the context (H11). Nothing writes a `.env` file into a build
    context. A build-phase value change changes H11's build fingerprint (secrets through a keyed HMAC, never a plain
    hash).
16. **Delivery:** agents fetch values with a **lease** over the link (H04): `config.lease { release, process }` is
    granted only to the node that holds a placement of that release; values live in agent memory and tmpfs, are
    re-leased after an agent restart, and are never written to disk unencrypted (H04 A-H04-9). Kubernetes apply mode
    (H07) receives resolved values for its Secrets; GitOps mode keeps ExternalSecret references (spec 021 render).
17. **Files:** `file { mount_path (absolute, not under /proc, /sys, /dev), mode (0444 default), uid, gid, render }`;
    content ≤ 1 MiB each, 16 MiB per resource. Secret files mount from tmpfs; plain files from an agent-written
    read-only file. `render: true` expands `${{ }}` inside the content (secrecy propagates).

### 3.6 Backends and versions

18. **Where a secret value lives:** the variable's `backend` (default: the existing selection order for its project;
    `ever` for workspace scope). Write-only backends (`secrets-github`) are refused for hosting variables (the agent
    must read them back).
19. **External references:** `p_secrets.bindings (id sbd_…, workspace_id, backend, label, config jsonb,
    credential_sealed, assignments [{ project_id, environment_ids[] }])` binds a secret manager; keys resolve only for
    resources in an assigned project/environment. Contract: `SecretsBackend::resolve_ref(binding, path, key,
    version?) → (SecretValue, version)` and `list_keys(binding, path)` (names only), both default `Unsupported`.
    Implemented by `secrets-openbao` (KV v2 versions), `secrets-doppler`, and new reference-only providers
    `secrets-aws` (Secrets Manager + SSM Parameter Store, AWS SDK for Rust, Apache-2.0), `secrets-gcp` (Secret
    Manager, Apache-2.0 client), `secrets-azure` (Key Vault, MIT client), `secrets-infisical` (REST through
    `outbound`). Members see binding and key **names** for autocomplete, never values.
20. **Versions:** `secrets-ever` keeps the last 10 versions of every value for 30 days
    (`p_secrets_ever.secret_versions`, same envelope); releases pin `(address, version)`. External versioned
    backends pin their version id. A rollback (H10) to a release whose pinned version has expired uses the current
    value and says so.

### 3.7 Change, drift, rotation

21. **Every write bumps `version`, writes an audit row (names, scope, kind; never values) and emits
    `variables.changed { ids, names, scope }`** in one transaction.
22. **Drift:** a schedule (and every `variables.changed`) recomputes each affected resource's `config_hash`; when it
    differs from its current release's, the resource gets condition `ConfigChanged { names[] }` and the console shows
    "Configuration changed — deploy to apply". External keys are re-checked for new versions every 15 minutes.
23. **Policy per resource** `config_change: notify (default) | redeploy | restart`: `redeploy` asks H10 for a deploy
    without a build (a new release with the current configuration); `restart` is for files and values read at start
    only when the user knows no release is needed. Previews (H12) default to `redeploy`.

### 3.8 Import, export, visibility

24. **`.env` import** (`dotenvy` grammar, MIT): `KEY=value`, quotes, multi-line quoted values, `export ` prefix,
    comments; `${VAR}` stays literal unless `--expand`. A dry run lists create/update/unchanged/conflict; names matching
    `*_KEY`, `*_SECRET`, `*_TOKEN`, `*PASSWORD*`, `*_DSN`, `DATABASE_URL`, and values that look like secrets (decision 26's
    heuristics), default to `secret`. Same in the console's
    bulk editor (the resource's variables as `.env` text, secrets shown as `<set>`).
25. **Export:** `.env` or JSON of names, sources and plain values for `secrets:read`; with secret values only for
    `secrets:manage`, audited `secrets.exported`, never to a console session (R81).
26. **Visibility:** secret values are never returned after they are set (R80); plain values that look like secrets
    (the `apps` validator's heuristics: key-like prefixes, high-entropy strings ≥ 20 characters, URLs with passwords)
    are flagged with "make secret". H23 adds per-environment bindings (developers may edit `staging`, not
    `production`).
27. **Redaction:** `redact::Redactor::new(values)` replaces every secret value of ≥ 8 bytes (and its base64 and
    URL-encoded forms) with `[redacted:NAME]`; H11 build logs and the agents' log shippers use it before anything
    leaves the node, and H16 reuses it for runtime and edge logs. Setting a secret shorter than 8 bytes warns that
    logs cannot hide it.

### 3.9 Surfaces (constitution IX)

28. **Actions:** `variables.list|get|set|unset|rotate|import|export|resolve` (resolve = names, sources, plain values,
    `<set>` for secrets), `secrets.bind|unbind|keys` for external bindings. REST (plugin prefix `/v1/secrets`):
    `/v1/secrets/variables?workspace={w}|project={p}|environment={e}|resource={id}` (list and set at that scope),
    `/v1/secrets/variables/{id}[:rotate]`, `/v1/secrets/resources/{id}/variables[:import|:export]`,
    `/v1/secrets/resources/{id}/config` (resolved view), `/v1/secrets/bindings[/{id}/keys]`.
    CLI `ever-one vars list|set|unset|import|export|rotate|resolve`, `ever-one secrets bind|keys`. MCP tools.
    Permissions: the existing `secrets:read`, `secrets:write`, `secrets:manage`. Topic: the existing `secrets:<workspace>`
    topic with `variables.changed` (fields `ids, names, scope, project_id, environment_id, resource_id`) and
    `config.drifted` (`resource_id, names`).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/secrets` | T1 | `SecretTarget.slot`; `resolve_ref`, `list_keys`, `versions` defaults; module `config` (`ConfigResolver` slot, `ResolvedConfig`, expression parser); module `redact` |
| `crates/contracts/resources` | T1 | `KindRegistration.outputs` (additive) |
| `crates/plugins/secrets` | T4 | variables, bindings, resolver, drift schedule, import/export, leases, actions, routes |
| `crates/plugins/secrets-ever` | T4 | `secret_versions`, slot addressing |
| `crates/plugins/secrets-openbao`, `secrets-doppler` | T4 | `resolve_ref`, `list_keys`, version polling |
| `crates/plugins/secrets-aws`, `secrets-gcp`, `secrets-azure`, `secrets-infisical` | T4 | new reference-only providers |
| `crates/runner-agent` (agent) | — | `config.lease` client, tmpfs files, redactor in log shipping |
| `packages/plugins/secrets` | — | Variables tab (table + `.env` editor with autocomplete of names, outputs and external keys), shared-variables page with "used by", bindings page |

## 5. Surfaces

See decision 28. The resource page's Variables tab shows every value with its source chip (resource, environment,
project, workspace, reference, external, generated, predefined) and the drift banner.

## 6. Acceptance criteria

- **A-H09-1** Every existing secrets, Zero injection and export test passes unchanged; the proofs of rules R45, R80 and
  R81 pass.
- **A-H09-2** Precedence and injection follow decision 5 (property test over random scope sets; shared values absent
  unless referenced or `inherit`, with an inherited one as control).
- **A-H09-3** No release row, deployment row, event, audit row or log line contains a secret value (planted-value
  scan across `p_resources`, `p_deployments`, `p_secrets`, `p_logs`, outbox; a deliberately logged value is the
  control).
- **A-H09-4** The expression parser is linear (fuzz with 1 MiB inputs under a time bound), refuses cycles and unknown
  names, and propagates secrecy (every combination of plain/secret parts).
- **A-H09-5** Cross-project references resolve to the same-named environment, refuse secret outputs and refuse callers
  without `resources:read` (404 semantics).
- **A-H09-6** Build secrets never appear in image layers or history (scenario 3, with the leaking control).
- **A-H09-7** Generated values are created once, survive 100 releases unchanged, and change only through `rotate` with
  the typed confirmation.
- **A-H09-8** Leases are refused to a node without a placement of the release; secret files are on tmpfs only (node
  sandbox scan, control file on disk).
- **A-H09-9** External references: OpenBao dev container and fakes for the four new providers resolve pinned versions;
  a version bump raises `ConfigChanged` within one polling period (fake clock).
- **A-H09-10** Drift: a variable change marks exactly the resources whose `config_hash` changes; `redeploy` policy
  triggers H10 with zero builds.
- **A-H09-11** `.env` import fixtures (quotes, multi-line, `export`, comments, CRLF) parse as specified; the dry run
  changes nothing.
- **A-H09-12** Redaction hides values ≥ 8 bytes and their base64/URL-encoded forms in build and runtime log batches.
- **A-H09-13** Rollback within 30 days restores pinned secret versions; past retention it uses the current value and
  reports it.
- **A-H09-14** Every action is reachable from REST, CLI and MCP; secret values are never returned by any of them.
- **A-H09-15** Predefined variables (decision 13) reach a runtime process and a build with their values for that
  release; `PORT` defaults to the first HTTP port and a user-set `PORT` wins; `predefined: false` removes them; a
  variable named `EVER_ONE_X` is refused.
- **A-H09-16** A resource in a `preview` environment never resolves a value scoped to `production`, directly or through
  a reference or `inherit` (refused, naming it); the same reference from a `production` resource resolves (control).
- **A-H09-17** Flags hold: a release with an unresolved `required` variable is refused naming it (set → accepted,
  control); a `literal` value keeps `${{ … }}` as text; a `phase: build` value is absent at runtime and a `runtime`
  value absent from the build; `multiline` values survive delivery byte-equal.

## 7. Not in this spec

Database credential rotation with dual users (H14); per-environment edit rights (H23); per-ref preview overrides
(H12); runtime log storage and search (H16); a KMS for the seal key ring (H34); target-scoped ("server") variables
(later: use environment scope); Scaleway and Phase secret managers (later, one provider each on the same
`resolve_ref` contract).

## 8. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H09-1 | Workspace and project variables in resources | They reach a resource only by reference or `inherit: true` (decision 5); Zero keeps R45. |
| Q-H09-2 | Redaction threshold | 8 bytes (fewer false matches), with a warning below it. |
| Q-H09-3 | Secret version retention | 10 versions, 30 days. |
| Q-H09-4 | Default reaction to a configuration change | `notify`; previews `redeploy`. |
| Q-H09-5 | `secrets.provider` values `ever` and `ever-one` | `ever` is the token, `ever-one` an accepted alias; H09 does not touch `ever.yml`. |
| Q-H09-6 | Lower-case variable names for hosting | Allowed; Zero secrets keep the upper-case rule. |
| Q-H09-7 | Cross-project references | Non-secret outputs, same environment name, reader permission required. |

## 9. Constitution check

I (one plugin extended; every secret manager behind the existing contract with `secrets-ever` and fakes) ✓ · II
(`dotenvy`, `getrandom`, AWS SDK for Rust, GCP and Azure clients: MIT/Apache-2.0; bcrypt via `bcrypt` MIT) ✓ · III
(references and versions, never values, in releases; export for owners; Zero stays Git-first) ✓ · IV
(`variables.changed`, `config.drifted` live, allow-listed) ✓ · V (resolution is one indexed read per scope) ✓ · VI ✓ ·
VII (planted-value scans with controls) ✓ · VIII (`secrets-ever` needs nothing new) ✓ · IX ✓ · XII ✓ · XIII (D-H0) ✓.

## 10. Further rules

29. **Key-shape scrubber** (for H52): `redact::scrub_key_shapes(text)` hides what is shaped like a
    credential in text whose secret values the caller does not know (an agent's output, a pasted log): known token
    prefixes followed by at least 8 token characters, access key ids, JSON Web Tokens and PEM private keys become
    `[redacted:key]` or `[redacted:private-key]`, a URL's password `[redacted]`. A `Redactor` built from the actual
    values stays the first line (a password that looks like a word has no shape).

Left to the spec that uses them: variables derived from bindings and a credential lease for platform processes (H44,
H04); reserved `EVER_ONE_*` values for the cache and asset endpoints (H39; the prefix is refused for customer
variables); a secret lease to the egress proxy (H58, H04); `secrets.dev_lease`, `secrets:develop`, the `dev` flag and
the `lifecycle:<hook>` origin (H48, H49); `OTEL_*` values per environment (H54).
