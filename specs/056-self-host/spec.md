# Spec H35: Self-host — one command to a running Ever One, upgrades, its own backup, air-gapped installs

**Parents:** D-H0 ([H01](../022-resource-model/spec.md) §0); [H02](../023-durable-programs/spec.md) (programs, leases;
its §6 leaves multi-replica self-host to this spec); [H04](../025-node-agent/spec.md) (agent, `doctor`, engine install,
`node-proto`, channels); [H06](../027-edge-domains-tls/spec.md) (edge, ACME, self-host wildcard);
[H15](../036-backups-restore/spec.md) (backups; its `instance` source, §3.10); [target architecture](../hosting/01-target-architecture.md)
§12; constitution VIII.
Anyone can self-host Ever One and any app on it, free forever; Ever Ops is self-hostable by any agency the same way as
Ever One. A self-host edition is a compose + Helm bundle with a CI boot job.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The installer**: `ever-one install` on a fresh Linux server — preflight, engine, config, Postgres, One, the local node agent, the edge, HTTPS, the first owner | new T2 crate `crates/installer`, subcommands in `crates/server`; a signed 60-line POSIX `install.sh` stub (`deploy/install/`) |
| **Release manifests and channels** (`stable`, `beta`, `edge`, pinned version), signature checks, update checks | `crates/installer::release`; plugin `instance` (`p_instance.releases`) |
| **Upgrades with rollback**: one click (single-host installs), `ever-one upgrade` (compose installs), `helm upgrade` (Kubernetes) | program `instance.upgrade` (H02) + agent `system.apply` (new `node-proto` command) |
| **One's own backup and restore around H15's `instance` source**: a recovery key for the seal keys, pre-upgrade proofs, `ever-one restore` onto a fresh server | `crates/installer::restore` (wraps H15's restore) |
| **Instance settings** stored in Postgres, env overrides shown as locked; maintenance mode; sign-up policy | new plugin `instance` (schema `p_instance`, routes `/v1/instance`) |
| **White-label**: product name, logos, accent colour, links, sign-in and email text | `p_instance.branding`; shell + mail templates read it |
| **Air-gapped installs**: an offline bundle with every image, the engine and the catalog snapshot; nodes fed by the control plane | `ever-one bundle build|install`; `/v1/instance/artefacts/*` |
| **Multi-replica control plane** (several `serve` and `worker` processes on an external Postgres) | core table `one_replica`; routing rules in decision 27 |
| **Kubernetes install**: the Helm chart | `deploy/helm/ever-one` |
| **Self-host CI**: install, upgrade-path matrix, restore and air-gap jobs on sandboxes | `tools/install-sandbox`, `.github/workflows/selfhost.yml` |

## 2. User scenarios

1. **One VPS, one command (P1).** An agency runs `curl -fsSL https://one-docs.ever.co/install.sh | sh -s -- --domain
   one.acme.dev --apps-domain apps.acme.dev --email ops@acme.dev` on a fresh Ubuntu 24.04 VPS. Five minutes later
   `https://one.acme.dev` answers with a valid certificate, the terminal prints a single-use claim link, the claimer becomes
   the instance owner, and the same VPS appears as a healthy node ready to run apps. *Test:* `install-sandbox` (Debian 12,
   Ubuntu 24.04, Alma 9, Ubuntu aarch64) against a local ACME server; the claim link works once.
2. **Compose stays the whole required set (P1).** `docker compose --profile app up` works unchanged; `--profile node`
   adds the local node agent. *Test:* the existing boot smoke plus a node-profile smoke.
3. **Upgrade with one click (P1).** The owner sees "1.5.0 available (stable)", reads the notes and clicks Upgrade. One takes
   a backup, pulls by digest, migrates, swaps its own containers and verifies itself; apps on every node keep serving.
   *Test:* upgrade N-1 → N under load: zero failed app requests; the console is unavailable ≤ 30 s.
4. **A bad release rolls back (P1).** The new version never becomes ready; the upgrade program restores the previous
   containers within 5 minutes and reports why. *Test:* fault-injected release whose `/readyz` fails.
5. **The server dies (P1).** The owner provisions a new VPS, points DNS at it and runs `ever-one restore --from
   s3://acme-backups/one/ --identity backup.key --recovery-identity recovery.key`. Accounts, workspaces, secrets and
   settings return; the other nodes reconnect without re-enrolment. *Test:* destroy the sandbox VM, restore on a new one, decrypt a planted secret.
6. **No internet (P2).** A bank installs from `ever-one-bundle-1.5.0-x86_64.tar.zst` on a network with no egress, adds two
   nodes, deploys a bundled image, and later upgrades with the next bundle. *Test:* `airgap-sandbox` with egress dropped;
   the packet log shows zero connections leaving the sandbox.
7. **Their own brand (P2).** "Acme Cloud" with its logos and accent colour on sign-in, shell, tab title and every email.
   *Test:* e2e on the branded pages and a captured email.
8. **Three replicas (P2).** Three `serve` and two `worker` replicas on managed Postgres; killing one mid-deploy loses
   nothing. *Test:* replica kill during an H03 rollout program; the program completes exactly once.

## 3. Decisions

### 3.1 Installer

1. **The installer is Rust, not a shell script.** `install.sh` is a stub of at most 60 lines: it detects the architecture,
   downloads the static `ever-one` binary for it (musl, the H04 static build), checks its SHA-256 against the value
   embedded in the stub, and runs `ever-one install "$@"`. Every other step is code in `crates/installer`, unit-tested
   and run through `node-sandbox`-style VMs. The stub is versioned per release and signed (decision 7).
2. **Install modes:** `single` (default: control plane + local node + edge on one host), `control-plane` (no local node),
   `replica` (join an existing installation: `--database-url`, `--seal-keys-file`), and Kubernetes via the Helm chart
   (decision 26). Every prompt has a flag and an environment variable (`--domain` / `EVER_ONE_DOMAIN`, …); `--yes`
   runs unattended; `--dry-run` prints the plan and changes nothing.
3. **Steps** (each idempotent, journalled in `/var/lib/ever-one/install.json` so a re-run resumes): `preflight` (H04's
   `doctor` checks plus: ports 80/443 free, ≥ 2 GiB RAM, ≥ 20 GiB free, not inside a container unless
   `--allow-container`) → `engine` (H04's embedded, checksummed engine script; an existing supported engine is reused) →
   `config` (writes `/etc/ever-one/one.env` mode 0600 with `ONE_SEAL_KEYS` from `ever-one keygen`, a random
   `POSTGRES_PASSWORD`, `ONE_PUBLIC_URL`, `ONE_TRUSTED_PROXIES` for the local edge, `ONE_DEV=0`; and
   `/etc/ever-one/compose.yml`) → `start` (`docker compose` with the `app` and `node` profiles; images by digest from the
   release manifest) → `enrol` (the local agent enrols with a single-use token from `ever-one instance enrol-local`) →
   `edge` (a system route `<domain>` → One on the local edge, H06 ACME) → `claim` (prints the claim link) → `summary`
   (URL, config paths, the seal-key warning, the backup command).
4. **Constitution VIII holds:** the generated `compose.yml` is the repository's `docker-compose.yml` plus a `node` profile
   (the agent container) and pinned digests; a golden test asserts the difference is exactly those keys. A host without
   the installer stays a supported install.
5. **The first owner** comes from a claim link `https://<domain>/claim/<token>` (256-bit, stored as SHA-256 in
   `p_instance.claims`, 24 h, single use). Claiming creates the account, makes it staff with every `admin:*` scope,
   enrols staff TOTP, and requires one working sign-in method before it finishes: SMTP (`mail-smtp`), a generic OIDC
   provider (`login-oidc`) or GitHub OAuth. **Break-glass:** `ever-one instance sign-in-link <email>` on the host prints a
   one-time sign-in link (audited `instance.break_glass`), so a lost mail server never locks the owner out.
6. **Domains:** `--domain` serves console and API on **one origin** (the binary already serves the SPA);
   `--apps-domain` sets H06's `ONE_EDGE_PROD_ZONE`/`ONE_EDGE_NONPROD_ZONE` to `<apps-domain>` / `dev.<apps-domain>`;
   without it only custom domains work. No third-party wildcard-DNS service by default; `--insecure-http` (IP, plain
   HTTP) exists for labs and says so on every page.

### 3.2 Releases, signatures, channels

7. **Signed artefacts.** Each release publishes `release.json` (version, channel, `published_at`, `min_upgrade_from`,
   `rollback_safe_to`, image digests for `ever-one`, `ever-one-agent`, the edge, Postgres and the builder, binary SHA-256 per
   architecture, migration count, notes) with a detached **minisign (Ed25519)** signature verified by the binary
   (`minisign-verify`, MIT) against public keys compiled in. The stub carries an OpenSSH signature (`install.sh.sig`,
   `ssh-keygen -Y verify`, present on every supported distribution); docs show the three-line check. Images are pulled
   only by the digests the signed manifest lists, so no separate image-signature check is needed at install (spec 020's
   signatures remain for the registry).
8. **Channels:** `stable` (tags from `main`), `beta` (from `stage`), `edge` (from `develop`), or a pinned version. The
   node agent's channel (H04 decision 15) defaults to the instance's. Release keys rotate by a release signed by the old
   and the new key; a binary accepts a manifest signed by any key it embeds.
9. **Update checks** fetch `channels/<channel>.json` daily from the release URL (setting `updates.check`, off in
   air-gapped mode). **Auto-update is off by default**; when on, only patch releases of the current minor install
   automatically, inside a window (default Sunday 03:00–05:00 instance time). Release notes appear as "What's new" in the
   console from the manifest (no separate changelog fetch).

### 3.3 Upgrades and rollback

10. **Migrations are expand-only within a minor.** A CI lint fails a migration with `DROP`, `RENAME` or a type change
    unless it carries `-- contract: <reason>` and the release's `rollback_safe_to` moves to that release. This makes
    rolling upgrades of replicas and container rollback safe.
11. **`instance.upgrade`** (H02 program, exclusivity group `instance`, `Refuse`): `resolve` (manifest, signature,
    `min_upgrade_from`; older installs step through each intermediate minor) → `preflight` (disk for the new images +
    the backup, every replica healthy) → `backup` (H15's backup of `instance`, then `prove(instance, 1 h)`; failure stops
    the upgrade; `--skip-backup` needs typed confirmation and is audited) → `prepull` (agent pulls by digest) → `migrate`
    (a one-shot `ever-one migrate` container of the new version) → `switch` (agent `system.apply`: start the new `serve`
    and `worker`, wait for `/readyz`, move the edge upstream, stop the old ones) → `verify` (the new version registers in
    `one_replica`; `/readyz`; a smoke action) → done. The program waits (`Wait`) during `switch`; the agent finishes it
    alone and the new worker resumes the program after the lease expires.
12. **Rollback:** on failure after `switch`, the agent restores the previous containers when the old version ≥
    `rollback_safe_to`; otherwise the program turns `NeedsHuman` with one button "Restore backup `bkp_…`". Apps never
    stop: they are served by the node edges, not by One.
13. **Three upgrade paths, one manifest:** single-host installs upgrade from the console; compose-only installs show
    `ever-one upgrade` (on the host, same steps without the agent); Helm installs show `helm upgrade` (a pre-upgrade Job
    runs `ever-one migrate`). The console never pretends it can upgrade what it cannot reach.
14. **Agent `system.apply` / `system.observe`** are additive `node-proto` v1 commands (H04 decision 13; an older agent
    answers `unsupported` and the console shows the host command). They act only on `ever.system=true` containers.

### 3.4 Instance backup and restore (with H15)

15. **H15 owns the instance backup** (its source `instance`: One's database dump, the config manifest, the `storage-fs`
    tree; seal keys only as a separate object for an operator-held second recipient, H15 decisions 33–34; `ever-one
    backups instance restore`). H35 adds what a self-host needs around it: the installer creates a **recovery age key
    pair**, prints the identity once with the seal-key warning, and configures it as that second recipient with
    `include_seal_keys` on, so a restore on a new server can decrypt every secret (Q-H35-3).
16. **Defaults the installer writes** into H15's `backups.instance` config: daily at 03:00 instance time, H15's default
    retention, and `/var/backups/ever-one` as the destination until an off-host one exists (the console shows a
    persistent warning "backups are on the same disk"). The upgrade program's `backup` step runs H15's backup and then
    `prove(instance, 1 h)` (H15 decision 34).
17. **`ever-one restore --from <url|path> --identity <file> --recovery-identity <file>`** on a fresh host: read the
    manifest's version, install **that** version, start an empty Postgres, run H15's `ever-one backups instance restore`
    into it, rebuild `/etc/ever-one` from the config manifest, the seal-key object and a fresh `POSTGRES_PASSWORD`, start,
    migrate when the binary is newer. It refuses an archive from a newer version and wrong identities. Nodes reconnect
    on their own when the public URL is unchanged (node CA and certificates are in the database); claim tokens and
    sessions are invalidated.
18. **The control-plane host's own workloads** (single mode) are redeployed by the reconcilers from their releases after
    a restore; their volumes and databases come back only from their own H15 backups. The restore summary lists which.

### 3.5 Instance settings, white-label, maintenance

19. **Plugin `instance`** stores settings as typed keys in `p_instance.settings`. Precedence: environment /
    `ONE_PLUGIN_CONFIG` → database → default; an environment-set key is shown locked ("set by the environment"). Changes
    are staff-only (new staff scope `admin:instance`), audited, emit `instance.settings_changed`, and apply live where the
    owning plugin supports `reconfigure`; otherwise the console says "restart required".
20. **Keys in v1:** `instance.name`; `signup.policy` (`open` | `invite_only` | `domains`, default `invite_only` on
    self-host, `open` on hosted) and `signup.domains[]`; `auth.methods` (enabled login plugins); `api.enabled`,
    `mcp.enabled` (default true); `api.allowed_cidrs[]`; `webhooks.allow_private` (the existing webhooks setting);
    `updates.channel|auto|window|check`; `edge.prod_zone|nonprod_zone`; `acme.email|directory`; `registry.mirror`;
    `catalog.source` (H22); `limits.servers_per_workspace` (10, exists) and `limits.workspaces_per_account`;
    `billing.mode` (`on` | `off`; a new `mode` in the billing plugin's settings: `off` records no meters, opens every
    gate and hides billing pages; installer default `off`, hosted `on`); `outbound.proxy` and `outbound.no_proxy`;
    `maintenance.mode` and `maintenance.banner`.
21. **Maintenance mode `read_only`** refuses every mutating `/v1` request and action with 503 `maintenance` (problem+json,
    the banner text), keeps reads, real time and sign-in working, and never affects workloads on nodes.
22. **White-label** (`p_instance.branding`): `product_name`, `short_name`, logos light/dark, favicon, `accent` (one hex;
    the kit derives tokens; refused below WCAG AA 4.5:1 against either theme's background), `default_theme`
    (`system` | `light` | `dark`, default `system` = constitution XI), `support_url`, `support_email`, `docs_url`,
    `footer_text`, sign-in title and subtitle, email sender name and footer, `powered_by` (default on). Images PNG, WebP or
    ICO ≤ 256 KiB under storage prefix `public/branding/`; no SVG, no custom CSS. `GET /v1/instance/info` (public) serves
    name, version, branding and enabled sign-in methods with an ETag; the SPA, `<title>`, the web manifest and every mail
    template use it. No licence key and no feature gate (constitution II, S15).
23. **No telemetry.** Nothing phones home; the only scheduled outbound request of a fresh install is the update check,
    which is a setting.

### 3.6 Air-gapped installs

24. **`ever-one bundle build --version V --arch A`** (run where internet exists) writes `ever-one-bundle-V-A.tar.zst` with
    the signed `release.json`, the static binary, OCI archives of every image in the manifest, the engine's static
    binaries (Docker Engine static packages, Apache-2.0), the catalog snapshot (H22) and the docs. `ever-one install
    --bundle <file>` verifies the signature, loads images into the local engine and the built-in registry (H11), and sets
    `updates.check=off`, `registry.mirror=<built-in>` and `catalog.source=bundle`.
25. **Nodes in an air-gapped install** get the engine, the agent image and workload images from the control plane
    (`/v1/instance/artefacts/<name>`, enrolment-token auth) instead of upstream repositories; ACME uses `acme.directory`
    (an internal ACME CA) or uploaded certificates (H06). With `outbound.proxy`, manifest hosts are checked by name
    before `CONNECT`; customer URLs (`outbound::public`) use the proxy only with `outbound.proxy_public=true` (SSRF
    protection then moves to the proxy, documented). Upgrades: `ever-one upgrade --bundle <file>`.

### 3.7 Kubernetes and multi-replica control planes

26. **Helm chart `deploy/helm/ever-one`** (Apache-2.0, ours): `serve` and `worker` Deployments, a pre-install/pre-upgrade
    Job `ever-one migrate`, external Postgres by Secret (no bundled HA database), `ONE_SEAL_KEYS` from a Secret or an
    ExternalSecret, Ingress or Gateway API, optional `node` DaemonSet off by default (clusters attach through H07).
    Ever's own installation keeps its GitOps path in the GitOps repository; the chart does not change it.
27. **Replicas** register in `one_replica` (role, version, commit, host, what its consumers want (decision 28a);
    registered before it serves or works, heartbeat 10 s, stale after 30 s, its row deleted when it stops; the image
    sets the commit, `ONE_BUILD_COMMIT`). Already
    replica-safe: schedules (one job per slot), durable consumers (advisory locks), real time (LISTEN/NOTIFY), rate limits
    (Postgres), programs (H02 leases). Per-process state: console relay and presence → the edge hashes `/rt/console/*` and
    `/rt/presence/*` by path (the relay's documented rule); node links → H04's dispatcher reaches the replica holding a
    link through Postgres (H04 decision 12a: the holder is in `p_compute.links`, keyed by this `one_replica` row, and
    each replica `LISTEN`s on its own channel `one_node_cmd_<replica id>`), as an installation that runs `serve` and
    `worker` as separate deployments needs.
28. **Rolling upgrades of replicas:** migrate (expand) → roll `serve` one at a time (drain 30 s) → roll `worker`; mixed
    versions coexist for at most one minor (decision 10). The console shows every replica with its version.
28a. **A durable consumer never moves its shared cursor past an event type its own build does not know while another
    build that knows it is on the stream.** Every replica of one installation shares each consumer's cursor (one pass at
    a time under its advisory lock), and a pass moves the cursor past the events its consumer does not want. A consumer
    that wants a list of types (the notifications router: the catalogue its build's plugins declare, and
    `notify.acknowledged`) gives that list (`EventConsumer::declares`), and the replica records it in `one_replica`
    (`consumes`, by consumer name). A pass stops before the first event its consumer does not want whose type a live
    replica of another build (another version, or the same version from another commit) records for a consumer of the
    same name: it handles what came before, leaves the cursor there, and goes on once that build's pass has taken the
    event. Without it, an older router reading the stream during an upgrade moved the cursor past a newer build's event
    types, and their notices were lost for good.
    - **One build never holds itself up:** replicas of one build with other settings (a plugin on in one and off in
      another) go on past what they do not want, as before. So does a consumer that wants by a rule, not a list.
    - **`serve` records the list too, though it runs no consumer:** `serve` rolls first, so a new type can be written
      before any new `worker` runs; the old workers wait before it until one does. Notices are late by the roll, not
      lost while the roll takes less than the bound (below); the consumer's lag shows the wait, and the worker logs once
      which event it waits before and for which build.
    - **A build gone is not waited for:** a replica stopped (row deleted) or silent for 30 s holds nothing, so a
      rollback or a crash never stalls the stream; an event only the gone build knew is then passed as before.
    - **A hold lasts at most `ONE_CONSUMER_HOLD_MAX`** (seconds, default 900; 0 holds for nothing), from the first pass
      that stopped before the event. The build waited for need not be newer, nor run a worker: a leftover `serve` pod
      that still beats, or a host left on an old build that declares a type the new build dropped. **While a pass holds,
      every later event for that consumer waits too, whatever its type**: the stream is one line, and the hold is at its
      head. Past the bound the pass moves on, as before this decision:
      - it logs once, at error, the event, its type and the builds it waited for;
      - it records the event in `one_consumer_passed` (consumer, event, type, builds), kept 30 days (the replicas'
        beat deletes older rows). The metrics show each consumer's count of those 30 days beside its lag:
        `one_consumer_passed_held_30d`, a gauge, since rows go;
      - it passes that type's later events at once, recorded the same way, until a replica that started since wants the
        type (the new build's worker, say), which is waited for again.

      So notices are late by the roll and by at most the bound, then passed and counted.
    - **From the release that brings it on:** a build from before it records nothing and holds nothing, so the
      upgrade to that release passes events as before, and the upgrades after it hold.
29. **Platform API on a self-host** (a self-hosted Ever Ops may point at a self-hosted One): `--platform-api`
    enables `ONE_PLATFORM_BIND` with an install CA created by `ever-one platform ca init` (production use of the spec 014
    issuance; `dev-ca` stays for development).

### 3.8 Uninstall

30. **`ever-one uninstall`** stops and removes the `ever.system` containers and the agent, and leaves every workload
    running (constitution III; H04 decision 16). `--purge` also deletes `/var/lib/ever-one` and `/etc/ever-one` after the
    operator types the instance name.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/installer` | T2 | new: preflight (reuses the agent's `doctor`), engine step, config writer, compose generation, release manifest + minisign verification, bundle build/install, restore, uninstall |
| `crates/server` | T5 | subcommands `install`, `upgrade`, `restore`, `uninstall`, `bundle`, `instance enrol-local|sign-in-link|claim-token`, `platform ca init`; `one_replica` heartbeat |
| `crates/db` | T2 | core migration `one_replica` |
| `crates/plugins/instance` | T4 | new: settings, branding, claims, releases, upgrades (program), maintenance gate, artefacts route, topic `instance` (staff) |
| `crates/plugins/admin` | T4 | staff scope `admin:instance` |
| `crates/plugins/billing` | T4 | `mode` setting (`on` default) |
| `crates/outbound` | T2 | `outbound.proxy` support (decision 25) |
| `crates/contracts/node-proto` + agent | T1 / — | `system.apply`, `system.observe`; agent module `system` (journalled, label-scoped) |
| `packages/plugins/instance` | — | Instance pages: Settings, Branding, Updates, Backups, Replicas; claim page; "What's new" |
| `deploy/install/install.sh`, `deploy/helm/ever-one` | — | stub (signed per release); chart |
| `tools/install-sandbox`, `tools/airgap-sandbox` | — | VM images and network policy for CI |

## 5. Surfaces

Staff actions (H36 decision 6) `instance.get_settings|update_settings|update_branding|check_updates|upgrade|
cancel_upgrade|rollback|backup_now|set_maintenance|list_replicas` on REST `/v1/instance/{info,settings,branding,releases,
upgrades,replicas,maintenance,artefacts/{name}}` (+ `POST /v1/instance/claim`), CLI `ever-one instance …`, MCP (staff
only) and the console's Instance section; host-only CLI `ever-one install|upgrade|restore|uninstall|bundle`. Events:
`instance.settings_changed`, `instance.update_available`, `instance.upgrade_started|succeeded|failed|rolled_back`,
`instance.maintenance_changed`, `instance.break_glass` (H17 declares the notified ones).

## 6. Acceptance criteria

- **A-H35-1** `install-sandbox` on Debian 12, Ubuntu 24.04, Alma 9 and Ubuntu aarch64: one command → `https://<domain>`
  valid (local ACME) within 5 minutes; the local node `healthy`; the claim link works once (a second use → 410).
- **A-H35-2** `docker compose --profile app up` boots unchanged; the generated `compose.yml` differs from the repository
  file only by the `node` profile and digests (golden test).
- **A-H35-3** A binary whose SHA-256 differs from the stub's value, and a `release.json` with a bad signature, are refused
  before anything changes; the untouched artefacts pass (control).
- **A-H35-4** Each preflight finding stops the install before the first change (fixture per finding; a clean host passes).
- **A-H35-5** Console upgrade N-1 → N with 200 req/s on apps on the local node and a second node: zero failed app
  requests; console gap ≤ 30 s; a verified pre-upgrade backup exists.
- **A-H35-6** A release whose `/readyz` fails is rolled back automatically within 5 minutes; a `-- contract:` migration
  makes the program stop at `NeedsHuman` instead (both fixtures).
- **A-H35-7** Upgrade-path CI: each of the last two minors → HEAD on `install-sandbox`, seeded data intact.
- **A-H35-8** The migration lint fails on a planted `DROP COLUMN` without `-- contract:` and passes with it.
- **A-H35-9** Restore on a new VM: accounts, workspaces, settings and branding equal; a planted secret decrypts; other
  nodes reconnect within 5 minutes without re-enrolment; a newer-version archive and a wrong identity are refused.
- **A-H35-10** Settings: env-set keys locked; changes audited and live; non-staff get 404 on every `/v1/instance` route
  except `info` and `claim`.
- **A-H35-11** `signup.policy=invite_only` refuses an uninvited sign-up; an invited one succeeds (control).
- **A-H35-12** Branding appears on sign-in, shell, tab title, web manifest and a captured email; an accent below 4.5:1
  is refused and a compliant one accepted.
- **A-H35-13** `airgap-sandbox`: install from bundle, two nodes join, a bundled image deploys, the next bundle upgrades;
  the packet log shows no connection leaving the sandbox (control: the same run with egress open shows the update check).
- **A-H35-14** A fresh install makes no outbound request except the update check (capture with `updates.check` on/off).
- **A-H35-15** Three `serve` + two `worker` replicas: a replica killed during an H03 rollout → the program completes
  exactly once (H02 harness counters); browsers on every replica receive the events; a console session re-attaches.
- **A-H35-16** `read_only` maintenance: every mutating route and action → 503 `maintenance` (route enumeration), reads
  and app traffic unaffected.
- **A-H35-17** `uninstall` keeps workload containers running (inventory diff); `--purge` without the typed name refuses.
- **A-H35-18** The Helm chart installs on `kube-sandbox`; `helm upgrade` runs the migrate Job before the new pods.
- **A-H35-19** With `--platform-api`, `platform-conformance` passes against the installed instance.
- **A-H35-20** Break-glass sign-in link works once and writes `instance.break_glass` to the audit log.
- **A-H35-21** Two builds of the notifications router on one stream, 1.4 and 1.5, only 1.5 declaring a type: the 1.4
  pass routes what it knows and stops before that type, the 1.5 pass routes it and what follows; with 1.5 gone (and a
  1.4 replica of other settings alive) the 1.4 pass moves past it (decision 28a).
- **A-H35-22** The hold's bound, set to 2 s, with 1.5 alive but never taking the type only it knows: within the bound
  the 1.4 pass waits before that event and what follows it. Past the bound it moves past the event, routes what follows,
  and records the event in `one_consumer_passed` with its type and the build that wanted it. A later event of that type
  is passed and recorded at once. A 1.5 replica that starts since is waited for again, and its pass routes the type.
  The beat's clean-up deletes a recorded event after 30 days, and `one_consumer_passed_held_30d` counts those days
  (decision 28a).

## 9. Not in this spec

Backup machinery, destinations, verification and the `instance` source (H15); the edge and ACME (H06); node bootstrap
(H04); the built-in registry (H11); catalog content (H22); moving workspaces or servers between installations (H37); an
HA Postgres for One itself (operator's choice; H29 covers databases One manages for users); per-workspace branding
(later spec); Ever's own installation (stays GitOps).

## 10. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H35-1 | Where releases and `install.sh` are served | GitHub Releases of `ever-co/one` + `https://one-docs.ever.co/install.sh`; `--release-url` / local files otherwise. |
| Q-H35-2 | Default channel and auto-update | `stable`; auto-update off; patch-only when switched on. |
| Q-H35-3 | Seal keys inside instance backups (H15 excludes them unless a second recipient exists) | The installer creates the recovery key pair and turns `include_seal_keys` on for it; the identity is printed once and never stored by One. |
| Q-H35-4 | White-label and the marks (trademarks are not licensed) | Free, no key; branding replaces the product name everywhere; "Powered by Ever One" on by default, removable. |
| Q-H35-5 | Theme default under branding | `system` (constitution XI); a brand may pick `dark`. |
| Q-H35-6 | Billing on self-host | `billing.mode=off` from the installer. |
| Q-H35-7 | One origin or an `app`/`api` split on self-host | One origin. |
| Q-H35-8 | Minimum hardware | 1 vCPU, 2 GiB RAM, 20 GiB disk (2 vCPU, 4 GiB, 40 GiB recommended). |
| Q-H35-9 | How far back an upgrade may jump | Two minors; older installs step through. |
| Q-H35-10 | Default sign-up policy on self-host | `invite_only` after the claim. |

## 11. Constitution check

I (an `instance` plugin; the installer is a library + subcommands; agent commands through `node-proto`) ✓ · II (minisign
verification MIT; Docker Engine static packages Apache-2.0; no licence key, no proprietary service) ✓ · III (uninstall keeps
workloads; backups and restore are the operator's; no telemetry) ✓ · IV (upgrade and settings events live) ✓ · V
(`/v1/instance/info` cached; replica heartbeats cheap) ✓ · VI ✓ · VII (sandbox e2e with controls for every refusal) ✓ ·
VIII (compose remains the whole required set; the installer only generates it) ✓ · IX (instance actions on four surfaces)
✓ · X ✓ · XI (branding within the design tokens; no custom CSS) ✓ · XII (`docs/self-hosting.md` rewritten to what exists)
✓ · XIII (D-H0) ✓.
