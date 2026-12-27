# Plan H35: self-host

Spec: [spec.md](spec.md). Constitution check: spec §11.

## 1. Data model

Core (`crates/db` migrations):

```sql
CREATE TABLE one_replica (
  id TEXT PRIMARY KEY,                       -- rep_<ulid>
  role TEXT NOT NULL CHECK (role IN ('serve','worker','serve+worker')),
  version TEXT NOT NULL, commit_sha TEXT NOT NULL, host TEXT NOT NULL,
  started_at TIMESTAMPTZ NOT NULL DEFAULT now(), heartbeat_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX one_replica_live ON one_replica (heartbeat_at);
```

Plugin `instance` (schema `p_instance`):

```sql
CREATE TABLE p_instance.settings (
  key TEXT PRIMARY KEY, value JSONB NOT NULL, updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_instance.identity (                -- one row
  install_id TEXT PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), mode TEXT NOT NULL
    CHECK (mode IN ('single','control-plane','compose','helm','hosted')));
CREATE TABLE p_instance.branding (                -- one row, id = 'default'
  id TEXT PRIMARY KEY, product_name TEXT, short_name TEXT, logo_light_key TEXT, logo_dark_key TEXT,
  favicon_key TEXT, accent TEXT CHECK (accent ~ '^#[0-9a-f]{6}$'),
  default_theme TEXT NOT NULL DEFAULT 'system' CHECK (default_theme IN ('system','light','dark')),
  support_url TEXT, support_email TEXT, docs_url TEXT, footer_text TEXT, sign_in_title TEXT,
  sign_in_subtitle TEXT, email_sender_name TEXT, email_footer TEXT, powered_by BOOLEAN NOT NULL DEFAULT true,
  etag TEXT NOT NULL, updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_instance.claims (
  token_sha256 TEXT PRIMARY KEY, expires_at TIMESTAMPTZ NOT NULL, used_at TIMESTAMPTZ, used_by TEXT);
CREATE TABLE p_instance.releases (
  version TEXT PRIMARY KEY, channel TEXT NOT NULL, manifest JSONB NOT NULL, signature TEXT NOT NULL,
  key_id TEXT NOT NULL, verified_at TIMESTAMPTZ NOT NULL, notes_seen_by TEXT[] NOT NULL DEFAULT '{}');
CREATE TABLE p_instance.upgrades (
  id TEXT PRIMARY KEY,                            -- upg_<ulid>
  from_version TEXT NOT NULL, to_version TEXT NOT NULL, program_id TEXT NOT NULL, backup_id TEXT,
  status TEXT NOT NULL CHECK (status IN ('running','succeeded','failed','rolled_back','needs_human')),
  reason TEXT, started_by TEXT, started_at TIMESTAMPTZ NOT NULL DEFAULT now(), ended_at TIMESTAMPTZ);
```

`p_billing` gains no table (the `mode` is a setting). `p_instance.settings.value` never holds a secret: secret-like keys
(proxy credentials) are refused and must be environment variables (the existing at-rest proof extended to `p_instance`).

## 2. Crates

- **`crates/installer`** (T2, no plugin dependency): `preflight` (calls the agent library's `doctor` checks, adds ports,
  memory, disk, container detection), `engine` (H04's embedded script, shared), `config` (env and compose writers,
  golden-tested), `release` (`Manifest`, `verify(manifest, sig, keys)` with `minisign-verify`, channel feeds),
  `bundle` (`build` streams OCI archives through the engine API; `install` loads them), `restore` (installs the
  archive's version, starts an empty Postgres, runs H15's `ever-one backups instance restore`, rebuilds `/etc/ever-one`
  from the config manifest and the seal-key object), `recovery` (age key pair for H15's second recipient), `uninstall`,
  `journal` (`/var/lib/ever-one/install.json`).
  Custom builds: `--image <ref> --trust-key <minisign pubkey>` accepts an operator-signed manifest.
- **`crates/server`**: the subcommands of spec §5; `serve`/`worker` write and refresh `one_replica`; `/readyz` reports
  the version; `ever-one platform ca init` (spec 014 issuance with a production CA).
- **`crates/plugins/instance`**: settings registry (each plugin may declare instance keys through a new
  `InstanceSettings` slot in `crates/contracts/staff` — the plugin-host merges env over database at boot and calls
  `reconfigure` on change); branding; claim and break-glass; maintenance gate (an axum layer the server installs from
  the slot, plus a check inside `invoke` for actions); H15 `backups.instance` defaults; `/v1/instance/artefacts/{name}`
  (engine packages and images for air-gapped nodes, enrolment-token auth, range requests).
- **Agent** (`crates/runner-agent`, module `system`): `system.apply { generation, services[] {name, image digest,
  command, env_file, health_url} }` with a local journal so it completes while One is down; `system.observe`.

## 3. Programs (H02)

| Program | Exclusive group | Steps |
|---|---|---|
| `instance.upgrade` | `instance` (Refuse) | `resolve` → `preflight` → `backup` (child: H15 `backups.run` for `instance`, then `prove(instance, 1 h)`) → `prepull` → `migrate` → `switch` (Wait on agent journal) → `verify` → done; `on_fail` → `rollback` or `NeedsHuman` |
| `instance.check_updates` | `instance-updates` (Refuse) | daily schedule: fetch channel feed → verify → upsert `releases` → emit `instance.update_available` once per version |
| `instance.auto_update` | `instance` (Queue) | inside the window, patch releases only → starts `instance.upgrade` |
| `instance.replicas_gc` | — | marks replicas stale after 30 s; deletes rows after 24 h |

## 4. Frontend

`packages/plugins/instance`: Settings (grouped keys, locked badges for env-set values), Branding (live preview in both
themes, contrast meter), Updates (channel, available versions, notes, Upgrade button with the program timeline from H02),
Backups (H15 list filtered to `instance`, "Back up now", restore instructions), Replicas (version, role, heartbeat),
Maintenance toggle; the public `/claim/:token` page; the "What's new" dialog. The shell reads `/v1/instance/info` for name,
logos, accent and theme before first paint (inline cached copy in `index.html`, refreshed by ETag).

## 5. Tests

- `install-sandbox`: QEMU images (Debian 12, Ubuntu 24.04, Alma 9, Ubuntu aarch64 under emulation) with a local ACME
  server (Pebble, MPL-2.0, test-only) and a DNS fake; scripted install, upgrade, restore.
- `airgap-sandbox`: the same image with nftables dropping all egress except the sandbox subnet; packet capture asserts.
- Upgrade-path matrix: the last two published minors, installed from their own bundles, upgraded to the HEAD build.
- Multi-replica: `crates/integration-tests` starts 3 `serve` + 2 `worker` processes on one Postgres with the H02 harness.
- Unit: config golden files, manifest verification (good, tampered, wrong key), migration lint fixtures.

## 6. Docs

`docs/self-hosting.md` rewritten to describe what exists (constitution XII), plus `docs/self-host/{install,
requirements,upgrade,backup-restore,air-gapped,kubernetes,replicas,settings,white-label,uninstall,manual-install}.md`.

## 7. Phases

1. `crates/installer` preflight + config + compose `node` profile + release verification; `install` single mode on the
   sandbox (A-H35-1…4).
2. Plugin `instance`: settings, claim, break-glass, maintenance, `/v1/instance/info` (A-H35-10, 11, 16, 20).
3. Upgrades: agent `system.*`, `instance.upgrade`, migration lint, rollback, upgrade-path CI (A-H35-5…8).
4. Recovery key, H15 instance defaults, `restore` (needs H15) (A-H35-9).
5. Branding (A-H35-12); no-telemetry capture (A-H35-14).
6. Bundles and air-gapped nodes, outbound proxy (A-H35-13).
7. Replicas, Helm chart, platform CA, uninstall (A-H35-15, 17, 18, 19); docs.
