# Spec H22: Service catalog — one-click open-source services from a curated, boot-tested catalog

**Parents:** D-H0 ([H01](../022-resource-model/spec.md) §0; manifest v2 `kind: "template"`, resource kind `service`),
[H03](../024-compute-targets/spec.md) (capabilities, placement), [H05](../026-node-runtime/spec.md) (stacks; the Compose
→ stack mapping, decision 17; the reader itself lives in the T2 crate `crates/formats::compose`, H37 decision 8),
[H06](../027-edge-domains-tls/spec.md) (routes, generated domains), [H07](../028-kubernetes-targets/spec.md), H09
(variables, generated values), H10 (releases), [H14](../035-managed-databases/spec.md) (managed databases; the licence
classes and the operated-software rule, decisions 8–9, crate `crates/contracts/licences`), H15 (backups before breaking
updates), [H30](../051-security-isolation/spec.md) (isolation, image scanning, trust domains),
[architecture](../hosting/01-target-architecture.md) §9.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The template format**: App manifest v2 with `kind: "template"`: upstream and licence block, inputs, generated values, a closed expression language, processes, files, databases, routes, requirements, smoke checks | `crates/contracts/catalog` (T1: types, JSON Schema `ever-template.v2.schema.json`, validator, expression evaluator) |
| **The `service` resource kind**: one deployed instance of a template revision | new plugin `catalog` (schema `p_catalog`) |
| **The catalogue**: sources (built-in signed bundle, remote signed sources, workspace private templates), categories, tags, search, bookmarks | `catalog` plugin |
| **Compose conversion tooling**: Compose files (with or without magic environment names, header comments or a TOML blueprint) → template + report | `ever-one catalog convert`; reader shared with H05 and H37 (`crates/formats::compose`) |
| **The curation pipeline**: lint, licence evidence, digest pinning, scan, boot test, smoke, upgrade test, arch matrix, nightly runs, an updater bot | repo `ever-co/one-catalog` + `tools/catalog-ci` (Rust) + program `catalog.verify` (One boots every template on its own lab targets) |
| **Template updates** for running services: notices, diffs, apply, opt-in automatic patch updates | `catalog` plugin |
| **Licence labels** on every template, applying H14's operated-software rule | `crates/contracts/licences` (H14) |
| **What the catalogue admits**: one template per upstream project, the admission bar and the exclusions | decisions 18 and 28 |

## 2. User scenarios

1. **One-click deploy (P1).** A member opens the catalogue, picks "Umami", sees no required input, clicks Deploy into
   `production` on node `fra-1`. One generates `APP_SECRET` (64 hex) and the Postgres password, creates the stack
   (Umami + Postgres with a volume), binds a generated domain and reports healthy in under 3 minutes. *Test:* the
   boot-test harness on `node-sandbox`; the e2e asserts generated values are secrets, not release config.
2. **Inputs and derived values (P1).** A template asks for `admin_email` (required) and derives an anon JWT signed
   by a generated secret. The values are generated once; a redeploy keeps them; `rotate` regenerates the secret and
   every value derived from it, then redeploys. *Test:* unit + e2e.
3. **Search (P1).** "s3" finds the object-storage templates by tags; category `files-storage` filters; a typo
   ("seaweddfs") still finds SeaweedFS. *Test:* seeded 2,000-template corpus, p99 < 50 ms.
4. **Licence policy (P1).** A template whose upstream licence is service-restricted shows its licence badge; deploying
   it to Ever-managed capacity is refused with `licence_restricted_on_managed_capacity`; on the workspace's own node it
   deploys after an admin acknowledges the licence once. *Test:* placement matrix (H14's rule).
5. **Convert a Compose file (P1).** `ever-one catalog convert docker-compose.yml` maps magic environment names and
   `${VAR:-default}` entries to generated values and inputs, writes `template.json` and a report listing every
   unsupported key; the result deploys as a private template. *Test:* fixture set (decision 23).
6. **Curation (P1).** A pull request adding a template runs lint, pins digests, scans, boots it on a lab node, runs its
   smoke checks and posts the result to the pull request; a template whose container never turns healthy fails with the
   last 100 log lines. *Test:* a deliberately broken template in the catalogue repo as control.
7. **Update available (P2).** Revision 4 of a running service's template bumps its image; the service page shows the
   notes, the image change and the plan diff; Apply rolls it out as a new release. A `breaking` revision of a
   data-bearing service first requires a backup younger than 24 h.
8. **A private catalogue (P2).** A workspace adds its own templates (console, API, `convert`, or a Git repository it
   connects); they are visible only in that workspace.
9. **Air-gapped install (P2).** A self-host without internet deploys from the bundle shipped inside the release;
   `ever-one catalog import <bundle>` loads a newer one.

## 3. Decisions

### 3.1 The template format

1. **A template is an App manifest v2 document with `kind: "template"`** (H01 decision 18), stored as JSON
   (`template.json`; YAML accepted on input by the CLI). Top level: `schema_version: 2`, `kind`, `id`
   (`^[a-z][a-z0-9-]{1,40}$`, never reused once retired), `revision` (integer, +1 on every published change), `name`,
   `summary` (≤ 120 chars), `description` (Markdown ≤ 8 KiB), `category` (decision 13), `tags[]` (≤ 10), `logo`
   (SVG or PNG ≤ 64 KiB), `links {website, docs, source}`, `upstream {project, repository, version, licence (SPDX
   expression), licence_evidence (URL of the LICENSE file at that version), images[] {ref, digest, provenance:
   official|community|catalog-built}}`, `requirements {arch[], min_memory_mib, min_disk_gib, gpu: none|optional|
   required, l4_ports[] {port, protocol}, byo_only: bool, reason}`, `inputs[]`, `generated[]`, `processes[]` (H01's
   process shape; `health_exempt: bool`; `scalable: bool`), `volumes[]`, `files[] {path, process, content ≤ 256 KiB
   | directory: true, mode}`, `databases[]`, `routes[]`, `jobs[]` (H19), `smoke[]`, `post_install` (Markdown ≤ 8 KiB),
   `min_one_version`, `update_policy` (`semver-minor` default | `semver-major` | `pinned`), `upgrade {from_revision,
   breaking, notes}`.
2. **Expressions** `${…}` form a closed grammar: references `inputs.<n>`, `generated.<n>[.<part>]`,
   `routes.<r>.url|host|port|path`, `processes.<p>.host` (internal name, H26/H05), `databases.<d>.url|host|port|name|
   user|password`, `service.name|id|environment`; filters `| base64`, `| urlencode`, `| json`, `| lower`. No
   functions, loops or conditionals; evaluation is linear; one evaluated string ≤ 4 KiB; reference cycles are refused
   at lint. **Secrecy propagates:** a string that references a secret value is itself a secret and reaches the
   workload as an H09 secret reference, never as release configuration (A-H22-3).
3. **Inputs:** `{name (^[a-z][a-z0-9_]{0,40}$), label, type: string|text|secret|int|bool|enum|email|url|domain|port,
   required, default, options[], pattern (the `regex` crate: linear time), help, advanced}`. A `secret` input never
   has a default. A `domain` input becomes a custom domain binding (H06) on the route it names.
4. **Generated values are H09's generators** (H09 decision 14, "H22 templates use the same generators"): `password
   {length 8–128 (32), charset alnum|ascii-printable|hex}`, `hex {bytes}`, `base64 {bytes, url_safe}`, `uuid`,
   `ulid`, `keypair {ed25519|p256|rsa-2048|rsa-4096}` (`${generated.<n>}` is the private part,
   `${generated.<n>.public}` H09's `<NAME>_PUBLIC`), `htpasswd {user}`, `username {prefix, length}`, `jwt {secret:
   <generated ref>, claims {…expressions}, alg: HS256}`. Templates add two **derived, non-secret** kinds computed once
   at creation: `email` (`admin@<primary route host>`) and `timestamp` (unix seconds); and they ask H09 for one
   additive parameter, `username.lowercase`. Values come from the OS CSPRNG, are made **once** at service creation,
   are stored as H09 secrets on the service and are never regenerated implicitly; `services.rotate <service> <name>`
   (typed name) is H09's `variables.rotate` applied to the value and every value derived from it (dependency order),
   then redeploys (H09 redeploy-on-change).
5. **Routes** get H06 generated domains (or domain inputs); `${routes.<r>.url}` resolves at release time (H01
   decision 14). A template marks one route `primary`; `public: false` routes stay internal.
6. **Databases** declared by a template default to `embedded` (a process of the stack with a volume, the upstream's
   own layout); when `replaceable: true` and the target offers H14, the deploy form offers "Use a managed database"
   (H14 resource; `databases.<d>.*` references point at it), recommended when backups are wanted.
7. **Refused at lint** (exceptions only with `requirements.byo_only: true` and a written `reason`): `container_name`;
   host port mappings (use routes or `l4_ports`); host networking or PID; privileged containers; engine socket mounts;
   images without a pinned version tag; build contexts (templates are image-only; built apps are H11's); host bind
   mounts other than declared `files`. `byo_only` templates are never placed on platform targets (H30).

### 3.2 The `service` kind

8. **Plugin `catalog`** registers kind `service` (H01). Spec: `{template: {id, revision, source}, inputs {non-secret},
   secret_inputs {refs}, managed_databases {d: res_id}, overrides {processes.<p>.resources, replicas where `scalable`,
   extra env}, auto_update: none|patch|minor}`. `compile` evaluates expressions → H01 Workload (secret-derived values as
   references) plus child resources (H13 volumes, H14 databases). Deploys go through H10 like any resource.
9. **Deploy** (`catalog.deploy`): validate inputs → licence and trust rules (decision 17, H30) → requirements against
   the target's capabilities (arch, memory, GPU, L4, isolation) → generate values → create the resource and its
   children → H10 deploy → show `post_install`. Health: every non-exempt process passes its probe; defaults are
   HTTP `GET /` < 500 on the primary route and TCP on the others.
10. **No lock-in:** `services.eject` turns a service into a plain `stack` resource with the same workload and the same
    secrets (no further template updates); `resources export` (H01) writes it as a manifest.

### 3.3 Sources, categories, search

11. **Sources:** (a) the **built-in bundle** compiled into every One release (`crates/plugins/catalog/bundle/`,
    `catalog.bundle` = tar.zst of `index.json`, templates and logos); (b) **remote sources** in `catalog.sources`
    config, default the official catalogue's release channel, fetched by the daily `catalog.sync` schedule (none when
    air-gapped); (c) **private templates** of a workspace (`p_catalog.templates` with `workspace_id`, ids prefixed
    `x-`), created by API, console, `convert`, or synced from a workspace Git repository on push (H08 read access).
    `min_one_version` hides templates this installation cannot run.
12. **Bundles are signed** with an Ed25519 key (private half held only by the catalogue's release job; public half
    pinned in the `catalog` plugin; two keys accepted during rotation). An unsigned or mis-signed bundle is refused, the
    previous one stays (A-H22-9). Digests pinned in a verified bundle count as signed for H11's `require_signed` (H30
    decision 24), so catalogue services deploy to production environments.
13. **Categories** (fixed, exactly one per template): `ai`, `analytics`, `automation`, `backend`,
    `bookmarks-reading`, `brokers`, `cms`, `communication`, `crm-erp`, `database`, `database-tools`, `devtools`,
    `documents`, `email`, `files-storage`, `finance`, `games`, `git`, `helpdesk`, `home-iot`, `identity-security`,
    `media`, `monitoring`, `networking`, `notes-knowledge`, `productivity`, `project-management`, `search`. Tags are
    free, lower-case.
14. **Search:** Postgres full text (`tsvector`, weights A name, B summary and tags, C upstream project and
    description) plus trigram similarity on names (`pg_trgm` when present, `ILIKE` otherwise); filters `category`,
    `tag`, `arch`, `licence_class`, `deployable_on=<target>`. Order: verified first, then deploys on this installation,
    then name. Budget p99 < 50 ms for 2,000 templates (constitution V). Bookmarks per account. No usage data leaves an
    installation.
15. **What a card shows:** verified badge (last boot pass, One version, archs), licence and class, requirements,
    `BYO only`, provenance of images, deploys on this installation.

### 3.4 Licences (H14 decisions 8–9 applied to templates)

16. **Labels:** every template carries its SPDX expression and the class from `crates/contracts/licences`
    (`permissive`, `copyleft`, `network-copyleft`, `service-restricted`; unknown → `service-restricted`). An `OR`
    takes the most permissive branch, an `AND` the most restrictive. Evidence (`licence_evidence`) is re-fetched by CI
    every 180 days; an expired or changed licence blocks the next release of that template until a maintainer
    re-classifies it.
17. **The operated-software rule** (architecture §9, H14 decision 9): a
    `service-restricted` template is **never placed on platform targets** (Ever-managed capacity); on the workspace's
    own targets it deploys after the per-workspace `licence_ack` (H14) for that SPDX id. `network-copyleft` deploys
    anywhere **only with unmodified upstream images** (`provenance` official, or catalog-built from an unpatched
    upstream tag); the service page links the upstream source. Constitution II (what One links) is untouched:
    templates are operated, never linked.

### 3.5 The curation pipeline

18. **The catalogue repository** `ever-co/one-catalog` (our template files Apache-2.0; upstream software under its own
    licences): `templates/<id>/{template.json, README.md, logo.svg, tests/smoke.json?}`, `licences.json` (class table
    overrides, kept in sync with `crates/contracts/licences`), `retired.json`. One template per pull request; review by
    one maintainer, two for `service-restricted` or `byo_only`. Admission bar: an active upstream (a release within 24
    months), an OSI or service-restricted-but-source-available licence (proprietary → refused), and ≥ 500 stars or a
    maintainer's written reason.
19. **Stages per changed template (and nightly for all):** C1 `ever-one catalog lint` (schema, expressions, decision 7)
    → C2 licence evidence + class → C3 digest pinning (tag → digest; multi-arch manifest checked against `arch`) →
    C4 image scan (H30 scanner; a known-exploited critical fails, the rest is reported) → C5 **boot test** → C6 smoke
    checks → C7 upgrade test (deploy the previous revision, upgrade, smoke again) → C8 arm64 boot (nightly, when
    declared). C1–C3 run in the build cluster (no third-party code runs); **C4–C8 run as the One program
    `catalog.verify` on dedicated lab node targets in the customer trust domain** (H30), never on the fleet cluster or
    the fleet's CI builder pool (architecture §13). One posts the result to the pull request as a commit status through
    `vcs-github`.
20. **Boot test** (`catalog.verify`): deploy with defaults (inputs filled from `tests/smoke.json` fixtures) on a fresh
    lab node with the edge and a local ACME server (H06 `edge-sandbox`) → wait healthy (10 min; 20 min for `heavy:
    true`) → smoke checks `{route, path, expect_status, expect_body_contains, timeout}` → record `boot_seconds`,
    peak memory, image bytes → destroy → orphan scan (H05) → node wiped.
21. **Results ship in the index:** `verification {status: verified|failing|unverified, at, one_version, arch[],
    boot_seconds, peak_memory_mib}`. Seven consecutive failing nightlies → `hidden` (listed under "show all", deploys
    with a warning) until it passes. Release gate of the catalogue: ≥ 95 % of shipped templates `verified`.
22. **The updater** (`catalog-ci updates`, daily): reads each image's tags from its registry (OCI distribution API,
    anonymous), proposes the newest tag allowed by `update_policy`, opens a pull request with `revision + 1`; CI runs
    C1–C7; patch and minor bumps merge on green, majors need a maintainer.

### 3.6 Conversion

23. **`ever-one catalog convert <compose.yml> [--meta <template.toml>] --out <dir>`** reuses the shared Compose reader
    (`crates/formats::compose`, H37 decision 8; H05's mapping) and
    adds: magic environment names (`SERVICE_URL_<NAME>[_<PORT>]`, `SERVICE_FQDN_<NAME>[_<PORT>]` → a route on
    process NAME and port PORT plus `${routes.<name>.url|host}`; `SERVICE_PASSWORD[_64]_<X>` → `password {length 32|64}`;
    `SERVICE_PASSWORDWITHSYMBOLS[_64]_*` → `password {charset ascii-printable}`; `SERVICE_USER_*` → `username
    {length 16}`; `SERVICE_LOWERCASEUSER_*` → `username {length 16, lowercase}`; `SERVICE_BASE64[_64|_128]_*` (a random
    string, not base64) → `password {length 32|64|128}`; `SERVICE_REALBASE64[_64|_128]_*` → `base64 {bytes}`;
    `SERVICE_HEX_32|64|128_*` → `hex {bytes 16|32|64}`; the two role-JWT names → `jwt` with `role` claims; `SERVICE_NAME_<SVC>` →
    `processes.<svc>.host`); `${VAR:-default}` → an input with a default; `${VAR:?}` → a required input; header
    comments (`# documentation:`, `# slogan:`, `# category:`, `# tags:`, `# logo:`, `# port:`) → metadata; TOML
    blueprint helpers (`${domain}`, `${password[:n]}`, `${base64[:n]}`, `${hash[:n]}`, `${uuid}`, `${jwt…}`,
    `${email}`, `${username}`, `${timestamp…}`; `[[config.domains]]` → routes; `[[config.mounts]]` → files;
    `[config.env]` → env); inline file `content:` volumes → files; `exclude_from_hc` → `health_exempt`. Every
    unsupported key is listed in the report, never dropped silently; `${randomPort}` becomes an L4 port request.
24. **Assistant drafting** (`catalog.draft`, an action): from a description, a repository URL or a pasted Compose
    file, the assistant writes a draft **private** template through `convert` + `lint`; nothing deploys until a person
    reviews it. Repository text is data, never instructions (constitution IX).

### 3.7 Updates of running services

25. A service records `template.id` and `revision`. A newer revision on its source shows **update available** with the
    notes, image changes and the H03 plan diff. `services.update` creates a release from the new revision (inputs and
    generated values kept; new generated values created; removed ones kept until the user confirms). `breaking: true`
    on a data-bearing service needs a successful H15 backup younger than 24 h and typed confirmation. `auto_update:
    patch|minor` applies matching revisions inside the service's `MaintenanceWindow` (H01 decision 28, default Sunday
    02:00 UTC for 120 minutes; waited for through H02's window gate, decision 9a); `pinned` never moves.
    Rollback = H10 rollback; the release `source` names the revision.

### 3.8 Surfaces and permissions

26. **Actions:** `catalog.search|get|deploy|convert|lint|draft|bookmark|unbookmark|import_bundle`,
    `catalog.sources.list|add|remove|sync`, `catalog.templates.create|update|delete` (private), `services.update|
    rotate|eject`. **REST:** `/v1/catalog/templates?q=&category=&tag=&arch=&licence_class=`,
    `/v1/catalog/templates/{id}[/revisions/{rev}]`, `/v1/catalog/categories`, `/v1/catalog/deploy`,
    `/v1/catalog/private-templates[/{id}]`, `/v1/catalog/sources[/{id}]`, `/v1/catalog/bookmarks`,
    `/v1/catalog/convert`, `/v1/catalog/services/{id}:update|:rotate|:eject`. **CLI:** `ever-one catalog
    search|show|deploy|convert|lint|import| sources …`, `ever-one services update|rotate|eject`. **MCP** tools per
    action. **Console:** `/catalog` gallery with two shelves, "Ever Apps" (first-party apps, spec 021 `GET /v1/apps`,
    installs via H20) and "Services" (templates); template page; deploy form; service page with the update banner;
    private templates page.
27. **Permissions:** `catalog:read` (every member), `catalog:create` (private templates, conversion), `catalog:manage`
    (sources, bundle import, licence acknowledgements); deploying needs `resources:write` in the target environment (H23
    scopes it).

### 3.9 What the catalogue holds

28. **One ships no service template:** the built-in bundle starts empty, and templates come from the catalogue
    repository (decision 18) and from a workspace's private templates (decision 11). The catalogue holds upstream
    open-source projects, one template per upstream project: variants of one project (with Postgres, MySQL or MariaDB,
    with or without a worker) become **one** template with a database choice. Not admitted: proprietary or freeware
    software, desktop operating systems, tools that manage container hosts or act as a hosting control plane, archived
    or abandoned projects, and entries specific to another hosting product. Bar: 100 templates boot green in one run
    (A-H22-15), and ≥ 95 % of shipped templates are verified (decision 21).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/catalog` | T1 | new: template types, JSON Schema, validator (JSON Pointers), expression evaluator, generator kinds |
| `crates/contracts/licences` | T1 | from H14; used as is (classes, `allowed_on`) |
| `crates/plugins/catalog` | T4 | new: kind `service`, sources, bundle verify/import, sync schedule, search, bookmarks, deploy, updates, `catalog.verify` program, pull-request status posting |
| `crates/formats` (H37) | T2 | `compose` reader shared with `convert` (H05 owns the mapping, H37 the crate; this spec adds the magic-name layer in `catalog`) |
| `tools/catalog-ci` | — | lint, licence evidence, digest pinning, updater, bundle build and signing |
| `packages/plugins/catalog` | — | gallery, template page, deploy form, service update banner, private templates |

## 5. Acceptance criteria

- **A-H22-1** The schema and validator refuse each decision-7 item and each malformed expression (unknown reference,
  cycle, string > 4 KiB, filter on a non-string) with its JSON Pointer; a clean template passes (control).
- **A-H22-2** Templates reach every H09 generator with H09's parameters and the two derived kinds (property tests on
  alphabet, length and format); a JWT verifies with its secret; a keypair's public part matches its private part.
- **A-H22-3** No release row, event, log line or program state of a service contains a generated or secret-input value
  (planted values; a leaking compile path as control).
- **A-H22-4** Generated values survive redeploys and updates unchanged; `rotate` changes exactly the value and its
  dependants and redeploys.
- **A-H22-5** Search: the decision-14 filters and typo tolerance on the seeded corpus; p99 < 50 ms on 2,000 templates.
- **A-H22-6** Licence placement matrix: `service-restricted` refused on a platform target and accepted on an own target
  after `licence_ack`; `network-copyleft` with a modified image refused (unmodified as control); `byo_only` never on a
  platform target.
- **A-H22-7** `convert` maps every magic name and helper of decision 23 on a fixture set of 40 Compose files with magic
  names, 20 TOML blueprints and the 30 H05 Compose fixtures; every unsupported key appears in the report.
- **A-H22-8** The boot test passes on a known-good template and fails with logs on a broken one; the orphan scan after
  destroy is empty (a leaked container as control).
- **A-H22-9** A bundle with a bad signature is refused and the previous bundle stays served; a valid one replaces it.
- **A-H22-10** Private templates are invisible to other workspaces (404) and searchable in their own.
- **A-H22-11** An update shows the plan diff; a breaking update without a fresh backup is refused; `auto_update: patch`
  applies only patch revisions, only in the window.
- **A-H22-12** `eject` yields a `stack` with an equal workload hash and the same secret references.
- **A-H22-13** Curation stages C4–C8 never run on a target outside the lab trust domain (placement assertion; a fleet
  target as control).
- **A-H22-14** Four-surface parity for every action (surface-parity test).
- **A-H22-15** 100 templates boot green in `catalog.verify` on lab nodes in one run.
- **A-H22-16** A `replaceable` database deployed as "Use a managed database" becomes an H14 resource that the
  service's `databases.<d>.*` references resolve to and that H15 backup policies and H14 rotation apply to; its
  processes stay editable through `overrides` (control: the embedded default deploys as a stack process).

## 6. Not in this spec

Building apps from source (H11); the general Compose, Kubernetes and Helm import (H37); managed database engines (H14);
backups (H15); per-tenant apps from vendors (H20); a public marketplace with third-party publishers and revenue (not
planned: billing is time only); usage telemetry across installations (never by default); the Zero framework plugin
catalogue (`integrations`, unchanged).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H22-1 | Operated-software licence rule for catalogue services (Q-H14-1) | As decision 17 says: service-restricted never on Ever-managed capacity, allowed on own targets after acknowledgement; network-copyleft only with unmodified images. |
| Q-H22-2 | Where boot tests of third-party images run | Dedicated lab nodes in the customer trust domain (rented capacity), driven by One itself; never the fleet cluster or its CI build pool. |
| Q-H22-3 | Admission bar for a template | Active upstream (release within 24 months), not proprietary, ≥ 500 stars or a maintainer's reason. |
| Q-H22-4 | Embedded or managed database by default | Embedded (upstream fidelity); managed offered where `replaceable`. |
| Q-H22-5 | Automatic updates of running services | Off by default; patch/minor opt-in per service. |
| Q-H22-6 | How the catalogue reaches an installation | Inside the release: the bundle ships with One. |
| Q-H22-7 | Game servers whose server software is proprietary | Excluded from the catalogue. |

## 8. Constitution check

I (a plugin; kinds through H01's contract; sources and scanners behind contracts with fakes) ✓ · II (no new linked
dependency outside MIT/Apache; operated software follows decision 17) ✓ · III (templates are addresses and recipes;
generated values sealed; `eject` and export remove lock-in) ✓ · IV (service status and catalogue sync live) ✓ · V
(search budget) ✓ · VI ✓ · VII (A-H22-1…15 with controls) ✓ · VIII (the built-in bundle needs no service) ✓ · IX
(§3.8; repository text is data) ✓ · XII (the gallery shows verification honestly) ✓ · XIII (D-H0) ✓.
