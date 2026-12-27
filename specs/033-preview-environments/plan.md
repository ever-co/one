# Plan H12: preview environments

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_resources (H01's plugin; expand migration owned by this spec's phase 1)
ALTER TABLE p_resources.resources
  ADD COLUMN IF NOT EXISTS ref_key TEXT NOT NULL DEFAULT '',
  ADD COLUMN IF NOT EXISTS preview_of TEXT,
  ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ,
  ADD COLUMN IF NOT EXISTS disposable BOOLEAN NOT NULL DEFAULT false;
CREATE UNIQUE INDEX IF NOT EXISTS resources_name_ref
  ON p_resources.resources (environment_id, name, ref_key) WHERE deleted_at IS NULL;
-- then (contract step, a later migration) drop the old resources_name index

-- p_previews
CREATE TABLE p_previews.settings (
  project_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, settings JSONB NOT NULL,   -- every key of spec §3 with defaults
  updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE p_previews.previews (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, ref_key TEXT NOT NULL,
  origin TEXT NOT NULL CHECK (origin IN ('pr','branch','manual')),
  host TEXT, repo TEXT, number INT, head_sha TEXT, head_ref TEXT,
  trust TEXT NOT NULL CHECK (trust IN ('trusted','untrusted')), approved_sha TEXT, approved_by TEXT,
  status TEXT NOT NULL CHECK (status IN ('pending_approval','creating','ready','failed','limited','sleeping','destroying','destroyed')),
  comment_ref TEXT, comment_hash TEXT, comment_updated_at TIMESTAMPTZ,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), last_deployed_at TIMESTAMPTZ, expires_at TIMESTAMPTZ NOT NULL,
  destroyed_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX previews_live ON p_previews.previews (project_id, ref_key) WHERE status <> 'destroyed';
CREATE INDEX previews_expiry ON p_previews.previews (expires_at) WHERE status NOT IN ('destroying','destroyed');
CREATE TABLE p_previews.members (
  preview_id TEXT REFERENCES p_previews.previews(id), template_resource_id TEXT NOT NULL,
  instance_resource_id TEXT, database_mode TEXT, PRIMARY KEY (preview_id, template_resource_id)
);
```

## 2. Contracts

- `crates/contracts/resources`: `Resources::create_instance(&mut PgConnection, InstanceRequest { template, ref_key,
  environment (preview), placement, size_caps, disposable, expires_at }) -> ResourceId` and `remove_instance`; resource
  DTOs carry `ref_key`. H09's resolver reads `ref_key` for decision 5's lookup order (sibling → base → refuse).
- `crates/contracts/vcs`: `CommitState`, `set_commit_status`, `upsert_pr_comment` (marker search, then edit or create),
  `report_deployment`; conformance scenarios added to H08's kit.
- Uses: `DeployRequests` (H10, with `preview_ref`), `DatabaseEngines` (H14: `create_database`, `create_instance`),
  `Restores` (H15: `restore_to_new`), `DatabaseForks` (H29: `fork`), `BuildPrograms` trust flag (H11). Each contract
  without a provider narrows the available modes; the settings form shows only modes with a provider.

## 3. Programs and consumers (H02)

| Name | Kind | Steps |
|---|---|---|
| `previews.on_pull_request` | consumer of `source.pull_request` | settings and filters → trust → upsert group → start or signal `previews.reconcile`; `closed`/`merged` → `previews.destroy` |
| `previews.on_branch` | consumer of `source.changed` (branch patterns), `source.ref_deleted` | as above for `branch:` refs |
| `previews.reconcile` | program per group (group `preview:<id>`, `Supersede`) | `gate` (caps, budget, approval wait on semaphore `approve`) → `instances` (create/update members) → `databases` (per mode; `sanitize` before apps) → `deploy` (`DeployRequests` per instance, `WaitChildren`) → `seed` → `feedback` (status + comment) → `ready`; `on_fail` → feedback `failure` |
| `previews.destroy` | program per group | `feedback(pending)` → routes and processes (instances' destroy through H03) → databases/volumes → rows purged → reservations kept → final comment → `destroyed` |
| `previews.expire` | schedule hourly | idle TTL, max age, sleep, budget checks |
| `previews.sweep` | schedule 04:00 UTC | provider `pull_request` state for open groups; orphan instances |
| `previews.feedback` | coalescer (job keyed per pull request, 30 s debounce) | render comment (template in code, HTML-escaped), skip when `comment_hash` unchanged |

## 4. Trust evaluation

`trust = trusted` iff `head_repo == base_repo` and `author_permission ∈ {write, admin}` and the author is not a bot
(unless listed). Approval comments: H08 forwards `vcs.pull_request` with action `commented` only when the body is
exactly `/ever preview` (a new normalised action added here, carrying the commenter login); `previews` checks the
commenter's permission through the provider before recording `approved_sha = head_sha`.

## 5. Frontend (`packages/plugins/previews`)

Project Previews page (live on `previews:<workspace>`): one row per group with pull-request link, trust badge,
instance URLs, database mode, status, expiry; actions approve (with the head SHA shown), wake, extend, destroy.
Settings form with every key, its default and an explanation; a "test with a pull request" helper that shows the
comment preview. A "preview of …" banner and an expiry chip on instance resource pages.

## 6. Tests

Unit: trust matrix, settings validation, comment rendering (escaping, no secrets), host labels (10,000 refs).
Integration on real Postgres with fakes for VCS (four hosts), builder, target, H14/H15/H29: every scenario of spec §2,
crash injection in `previews.reconcile` and `previews.destroy`, caps property test. Planted-secret scans for untrusted
builds and containers (with H11 and H09). The spec 012 e2e suite unchanged.

## 7. Phases

1. Resource `ref_key` expand migration + `Resources` instance slot + `previews` skeleton + settings (A-H12-1).
2. Manual and branch previews end to end on fakes: instances, deploy, references, hosts, access (A-H12-8, 9, 12).
3. Pull requests on four hosts, trust and approvals, untrusted mode (A-H12-2, 3, 4, 5).
4. Feedback: commit statuses and comments per host (A-H12-11).
5. Databases and seeds (as H14/H15/H29 contracts land; `database` and `instance` first) (A-H12-6, 7).
6. Lifetime, sweep, caps, budget, sleep (A-H12-10, 13).
7. Surfaces, console, docs (`docs/platform/previews.md`) (A-H12-14).
