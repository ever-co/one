# Plan H22: service catalog

Spec: [spec.md](spec.md). Constitution check: spec §8. Needs H01, H03, H05, H06, H09, H10, H14 (licences crate);
H30 for scanning and trust domains (without H30, C4–C8 run without the scan gate and only report).

## 1. Data model (`p_catalog`)

```sql
CREATE TABLE p_catalog.sources (
  id TEXT PRIMARY KEY,                       -- csrc_<ulid>; 'builtin' for the compiled bundle
  workspace_id TEXT,                         -- NULL = installation-wide
  kind TEXT NOT NULL CHECK (kind IN ('builtin','remote','git')),
  url TEXT, repo JSONB, public_keys TEXT[] NOT NULL DEFAULT '{}',
  bundle_sha256 TEXT, bundle_version TEXT, synced_at TIMESTAMPTZ, last_error TEXT,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_catalog.templates (
  source_id TEXT NOT NULL REFERENCES p_catalog.sources(id),
  id TEXT NOT NULL, revision INT NOT NULL, workspace_id TEXT,       -- workspace_id set for private templates
  document JSONB NOT NULL,                                          -- validated template v2
  category TEXT NOT NULL, tags TEXT[] NOT NULL DEFAULT '{}',
  licence_spdx TEXT NOT NULL, licence_class TEXT NOT NULL,
  verification JSONB, hidden BOOLEAN NOT NULL DEFAULT false, retired BOOLEAN NOT NULL DEFAULT false,
  search tsvector NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (source_id, id, revision)
);
CREATE INDEX templates_search ON p_catalog.templates USING gin (search);
CREATE INDEX templates_latest ON p_catalog.templates (id, revision DESC) WHERE NOT retired;
-- trigram index on (document->>'name') created only when pg_trgm is available (checked at migration time)
CREATE TABLE p_catalog.bookmarks (account_id TEXT NOT NULL, template_id TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (account_id, template_id));
CREATE TABLE p_catalog.deploy_counts (template_id TEXT PRIMARY KEY, n BIGINT NOT NULL DEFAULT 0);
CREATE TABLE p_catalog.verifications (
  id TEXT PRIMARY KEY,                       -- cver_<ulid>
  template_id TEXT NOT NULL, revision INT NOT NULL, arch TEXT NOT NULL, trigger TEXT NOT NULL,  -- pr|nightly|manual
  pr JSONB, status TEXT NOT NULL CHECK (status IN ('running','passed','failed','error')),
  boot_seconds INT, peak_memory_mib INT, image_bytes BIGINT, log_tail TEXT, program_id TEXT,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ
);
```

Services are `p_resources.resources` rows of kind `service` (H01); generated values and secret inputs live in the
workspace's secrets backend (H09) under `svc/<resource id>/<name>`; licence acknowledgements are H14's `licence_ack`.

## 2. Contracts

- `crates/contracts/catalog` (T1, new): `Template`, `Input`, `Generated` (H09's generator spec type re-used, plus the
  derived `email` and `timestamp`), `Expr` (parser + evaluator: references, filters, secrecy flag), `Requirements`,
  `Smoke`, `validate(&Template) -> Vec<Problem>`, `schema()` (schemars → `ever-template.v2.schema.json`, golden),
  `Bundle { index, templates, signature }` with `verify(bundle, keys)`. Uses `ed25519-dalek` (BSD-3-Clause) and
  `regex` (MIT/Apache-2.0); value generation itself is H09's code.
- `crates/contracts/licences` (H14): `classify(spdx) -> Class`, `allowed_on(scope, provenance)`.
- `crates/contracts/resources`: `service` `KindRegistration`.

## 3. Programs (H02) and schedules

| Program | Steps |
|---|---|
| `catalog.deploy` | `validate_inputs` → `policy` (licence, trust, requirements) → `generate` (H09 generators, once; idempotent per name) → `create_children` (volumes, managed databases) → `create_resource` → `deploy` (child: H10/H03 rollout) → `done` |
| `catalog.update` | `diff` → `backup_gate` (breaking + data: wait for an H15 backup < 24 h or fail) → `generate_new` → `release` → `deploy` → `done` |
| `catalog.rotate` | `regenerate` (value and dependants) → `release` → `deploy` |
| `catalog.verify` | `allocate_lab_node` (lab pool, H30 trust domain `customer-shared`, label `ever.lab=catalog`) → `deploy` → `wait_healthy` (10/20 min) → `smoke` → `measure` → `upgrade_test` (revision bumps) → `destroy` → `orphan_scan` → `wipe_node` → `report` (commit status via `vcs-github`, row in `verifications`) |
| `catalog.sync` (schedule, daily 04:00 UTC ± 30 min jitter) | fetch → verify signature → validate every template → swap atomically → event `catalog.synced` |
| `catalog.nightly` (schedule, 01:00 UTC) | start `catalog.verify` for every template (≤ 20 parallel, sharded by lab node) and mark `hidden` after 7 consecutive failures |

## 4. Conversion

`crates/plugins/catalog::convert`: Compose → the shared reader (`crates/formats::compose`, H37) → a stack manifest →
magic-name pass (decision 23 table, implemented as one ordered rule list with unit vectors per rule) → TOML blueprint
pass (`toml` crate, MIT/Apache) → header-comment pass → template + report `{mapped[], generated[], inputs[],
unsupported[], warnings[]}`. CLI `ever-one catalog convert`; action `catalog.convert` (≤ 256 KiB input).

## 5. Catalogue repository and CI

`ever-co/one-catalog`: layout of spec decision 18. Workflows run in the platform's build system (Argo Workflows)
for C1–C3 only: `catalog-ci lint`, `catalog-ci licences`, `catalog-ci pin`. C4–C8 are requested from One's
hosted dev installation by an authenticated webhook (`POST /v1/catalog/verifications`, deploy token of H23 scoped to
`catalog:manage` on the lab project) and reported back as the commit status `one/catalog-verify`. Release job:
`catalog-ci bundle --sign` attaches `catalog.bundle` to a release and bumps the built-in copy in `ever-co/one` by pull
request.

## 6. Frontend

`packages/plugins/catalog`: `/catalog` (shelves, search box with debounced live results, category rail, filters,
bookmarks), `/catalog/<id>` (description, requirements, licence, verification history, revisions, Deploy), deploy
form generated from `inputs` (advanced inputs folded), service page banner (update available, rotate, eject),
`/settings/catalog` (sources, private templates, licence acknowledgements).

## 7. Tests

Unit: validator, expression evaluator (property: no evaluation exceeds linear time on random inputs), generator mapping,
bundle signatures, convert rules. Integration (real Postgres): deploy/update/rotate/eject on `workload-fake`; search
budget on a 2,000-template seeded corpus; private template isolation; placement matrix with H14 classes.
Sandbox: `catalog.verify` on `node-sandbox` with a good and a broken template. Live: the nightly run on lab nodes
(dev installation).

## 8. Phases

1. Contract crate, schema, validator, generators, expressions (A-H22-1, 2).
2. `catalog` plugin: kind `service`, deploy, secrets handling, eject (A-H22-3, 4, 12).
3. Sources, bundle signing, sync, search, bookmarks, private templates (A-H22-5, 9, 10).
4. Licence policy wiring and requirements checks (A-H22-6).
5. Convert + assistant draft (A-H22-7).
6. `catalog.verify`, lab pool, nightly, updater, pull-request statuses (A-H22-8, 13).
7. Updates of running services (A-H22-11).
8. Console, CLI, MCP, docs (`docs/platform/catalog.md`), first 100 templates green (A-H22-14, 15).
