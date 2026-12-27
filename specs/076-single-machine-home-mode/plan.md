# Plan H55: single-machine and home mode

Spec: [spec.md](spec.md). Constitution check: spec §10.

## 1. Data model

```sql
-- p_home (every table carries workspace_id TEXT NOT NULL and created_at; omitted below where obvious)
CREATE TABLE p_home.setups (                      -- hst_…; one row per finished or resumed setup run
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, plan JSONB NOT NULL, journal JSONB NOT NULL DEFAULT '[]',
  source TEXT NOT NULL CHECK (source IN ('desktop','terminal','browser','answers')),
  status TEXT NOT NULL CHECK (status IN ('running','completed','failed')), created_by TEXT, finished_at TIMESTAMPTZ);
CREATE TABLE p_home.machines (                    -- hmc_…; groups the servers of one physical machine (ever.machine)
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL, is_local BOOLEAN NOT NULL DEFAULT false,
  os TEXT NOT NULL CHECK (os IN ('linux','windows','macos')),
  mode TEXT NOT NULL CHECK (mode IN ('native','wsl','krun','existing-engine')),
  server_ids TEXT[] NOT NULL DEFAULT '{}', roles TEXT[] NOT NULL DEFAULT '{}',   -- run, inference, backup-store
  power JSONB NOT NULL DEFAULT '{}', vm JSONB, last_resumed_at TIMESTAMPTZ);
CREATE TABLE p_home.reach (                       -- one row per workspace
  workspace_id TEXT PRIMARY KEY, mode TEXT NOT NULL CHECK (mode IN ('this_pc','home_network','outside')),
  name TEXT NOT NULL, zone TEXT, relay_ids TEXT[] NOT NULL DEFAULT '{}', issuer_host TEXT NOT NULL,
  console_published BOOLEAN NOT NULL DEFAULT false, agent_link_published BOOLEAN NOT NULL DEFAULT false,
  direct JSONB, power JSONB NOT NULL DEFAULT '{"keep_awake":"while_busy","on_battery":"defer"}', updated_by TEXT);
CREATE TABLE p_home.names (workspace_id TEXT NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,  -- console | app | trust
  service_id TEXT, machine_id TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY (workspace_id, name)); -- published | conflict | withdrawn
CREATE TABLE p_home.published (service_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, via TEXT NOT NULL, -- relay | direct
  tunnel_id TEXT, policy_id TEXT NOT NULL, host TEXT NOT NULL, created_by TEXT);          -- an app published outside
CREATE TABLE p_home.apps (                        -- home settings of an installed service (the service is H22's)
  service_id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, tile JSONB NOT NULL, position INT NOT NULL DEFAULT 0,
  checklist_done JSONB NOT NULL DEFAULT '[]', size TEXT, updates TEXT NOT NULL DEFAULT 'auto'
    CHECK (updates IN ('auto','notify','pinned')), level TEXT NOT NULL DEFAULT 'minor', skip TEXT[] NOT NULL DEFAULT '{}',
  wall JSONB, needs JSONB NOT NULL DEFAULT '{}');  -- need name → provider resource id and mode
CREATE TABLE p_home.grants (                      -- hgr_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, service_id TEXT NOT NULL,
  principal_kind TEXT NOT NULL CHECK (principal_kind IN ('user','group')), principal_id TEXT NOT NULL,
  level TEXT NOT NULL CHECK (level IN ('use','operate')), binding_id TEXT NOT NULL, created_by TEXT,
  UNIQUE (service_id, principal_kind, principal_id));
CREATE TABLE p_home.path_rules (                  -- hpr_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, service_id TEXT NOT NULL, path_prefix TEXT NOT NULL,
  audience TEXT NOT NULL CHECK (audience IN ('public','everyone','groups')), groups TEXT[] NOT NULL DEFAULT '{}',
  position INT NOT NULL, UNIQUE (service_id, path_prefix));
CREATE TABLE p_home.pairing_codes (               -- hpc_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, code_hash BYTEA NOT NULL, fingerprint TEXT, attempts INT NOT NULL DEFAULT 0,
  state TEXT NOT NULL CHECK (state IN ('open','claimed','approved','rejected','expired','locked')), server_id TEXT,
  machine_id TEXT, roles TEXT[] NOT NULL DEFAULT '{}', expires_at TIMESTAMPTZ NOT NULL, created_by TEXT, decided_by TEXT);
CREATE TABLE p_home.app_updates (                 -- hup_…; one row per update attempt
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, service_id TEXT NOT NULL, from_revision INT NOT NULL, to_revision INT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('pending','backing_up','deploying','verifying','done','rolled_back','restored','held',
    'skipped')), backup_id TEXT, started_once BOOLEAN NOT NULL DEFAULT false, reason TEXT, program_id TEXT, finished_at TIMESTAMPTZ);
CREATE TABLE p_home.diagnoses (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, machine_id TEXT NOT NULL, -- hdg_…; last 30 kept
  checks JSONB NOT NULL, worst TEXT NOT NULL CHECK (worst IN ('ok','warn','fail')), finished_at TIMESTAMPTZ);

-- p_idp
CREATE TABLE p_idp.keys (kid TEXT PRIMARY KEY, sealed_private BYTEA NOT NULL, public_jwk JSONB NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('next','active','retiring','retired')), rotated_at TIMESTAMPTZ);
CREATE TABLE p_idp.clients (                      -- idc_…
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, service_id TEXT UNIQUE, name TEXT NOT NULL, managed BOOLEAN NOT NULL,
  client_auth TEXT NOT NULL CHECK (client_auth IN ('basic','post','none')), secret_ref TEXT, sector TEXT NOT NULL,
  redirect_uris TEXT[] NOT NULL, post_logout_uris TEXT[] NOT NULL DEFAULT '{}', scopes TEXT[] NOT NULL,
  backchannel_logout_uri TEXT, rotated_at TIMESTAMPTZ);
CREATE UNLOGGED TABLE p_idp.codes (code_hash BYTEA PRIMARY KEY, client_id TEXT NOT NULL, account_id TEXT NOT NULL,
  session_id TEXT NOT NULL, redirect_uri TEXT NOT NULL, scope TEXT NOT NULL, nonce TEXT, challenge TEXT NOT NULL,
  expires_at TIMESTAMPTZ NOT NULL);                -- 60 s, single use
CREATE TABLE p_idp.grants (                       -- idg_…; refresh tokens and back-channel logout targets
  id TEXT PRIMARY KEY, client_id TEXT NOT NULL, account_id TEXT NOT NULL, session_id TEXT NOT NULL,
  refresh_hash BYTEA, scope TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ);
CREATE TABLE p_idp.consents (client_id TEXT, account_id TEXT, scopes TEXT[], at TIMESTAMPTZ, PRIMARY KEY (client_id, account_id));

-- p_fleets (phase 4)
CREATE TABLE p_fleets.fleets (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL, selector JSONB NOT NULL,
  app_set JSONB NOT NULL, rollout JSONB NOT NULL, "window" JSONB, generation BIGINT NOT NULL DEFAULT 1,
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active','paused')));
CREATE TABLE p_fleets.assignments (id TEXT PRIMARY KEY, fleet_id TEXT NOT NULL, server_id TEXT NOT NULL, template_id TEXT NOT NULL,
  service_id TEXT, revision INT, generation BIGINT NOT NULL, error TEXT, last_seen TIMESTAMPTZ, state TEXT NOT NULL CHECK (state IN
  ('pending','installing','running','failed','offline_pending')), UNIQUE (fleet_id, server_id, template_id));
-- elsewhere: p_instance.settings keys instance.profile and plugins.dormant (H35); template fields live in the template JSON
```

## 2. Contracts

- **`crates/contracts/lan`** (T1): `Record { name, addresses[], ttl_seconds: 120, service? }`; `trait LocalNames {
  publish(cx, machine, records[]) → Vec<Published>; withdraw(cx, machine, names[]); list(cx, machine); probe(cx,
  machine, name) → Free | Taken }`; registry `LocalNameProviders`. `lan-mdns` sends `lan.apply` to the machine's agent
  (or the desktop daemon through the agent on Windows and macOS). `lan-fake` records calls and can script a conflict.
- **`crates/hostvm`** (T2, host side): spec decision 11's trait; `VmSupport { available, reason?, engine_found }`,
  `VmStatus { state: absent | stopped | starting | running | failed, root_digest, memory_mib, disk_used_gib, ports[] }`.
  `hostvm-fake` keeps state in a directory and runs the Linux side as a child process so the setup e2e needs no VM.
- **`crates/contracts/catalog`** (additive, every field optional): `Template.home`, `Template.platform { min, max }`,
  `Process.delivery` (default `Image`), `Template.needs[]`, `Template.sso`. Slots: `NeedProviders { kind() ;
  plan(cx, need, target) → NeedPlan { mode, resource?, creates[] }; ensure(cx, service, need) → NeedOutputs (secret
  refs + plain values); release(cx, service, need, delete_data) }` and `UpgradeChecks { check(cx, to_version) →
  Vec<Blocker> }`. Fakes: `need-fake` (in `catalog`'s test support) returns scripted outputs.
- **`crates/contracts/issuer`** (H47): `issuer-local` implements `HostnameIssuer` for hosts under `.local`,
  `.localhost`, `home.arpa`; `order` signs at once; a public name returns `Refused(not_local)`.
- **`node-proto` v1 additions** (an older agent answers `unsupported`; the console then shows the host command):
  `lan.apply { records[] }`, `lan.status`, fact `power`, `engine: process` in `apply`, `link.mode: poll`,
  `hello.pairing { code_proof, fingerprint }`. Local daemon API (not `node-proto`): `status`, `start`, `stop`, `vm.*`,
  `forward.set`, `trust.install|remove`, `power.subscribe`, `owner_link`, `update.check|apply`, `uninstall`.
- **H23, H41:** roles `app-operator` and `app-user` are role definitions and `home` writes bindings through H23's slot
  (`binding_id` on the grant); walls, path rules and guest links go only through `ProtectionPolicies::put`.

## 3. Programs, consumers, schedules (H02)

| Program | Steps |
|---|---|
| `home.setup_finish` | create workspace, project, environment → write profile settings → reach (names, authority, trust) → roles (`inference.nodes.enable` when asked) → backup choice → `completed` |
| `home.app_install` | check requirements → plan needs → `catalog.deploy` → ensure needs and `idp` client → policy and grants (`everyone: use` unless the installer chose people) → tile, names, backup policy |
| `home.app_update` | spec decision 46: gate → backup + proof → deploy → verify → done, or rollback (+ restore when `started_once`) → hold |
| `home.reach_change` | new mode → names, certificates, tunnel and policy objects → `idp.issuer_host` → re-render clients → redeploy affected apps |
| `home.resume` | grace window → republish names → address probe and records → catch-up schedules |
| `home.diagnose` | host half (through the agent: daemon checks) and server half in parallel → findings → events |
| `home.pairing` | wait for the claim → show fingerprint → wait for approve or reject (15 min) → finish enrolment, set roles |
| `fleets.reconcile` (phase 4) | resolve selector → diff assignments → waves of child `home.app_install`/`home.app_update` per device |

Consumers: `resource.created|deleted` of kind `service` (tile, client, names); `catalog.revision_available` (an
`app_updates` row by policy); `compute.server.facts` (power, addresses → `home.ddns`); `compute.server.pending`
(pairing); `domains.host_changed` (redirect addresses); `backup.finished|failed` ("protected"); `instance.
settings_changed`. Schedules: `home.updates.nightly` (window, mains only), `home.names.verify` (5 min),
`home.diagnose.daily`, `idp.keys.rotate` (90 days, 7 days overlap), `idp.codes.sweep`. Exclusivity: one
`home.app_update` per service; one `home.reach_change` per workspace.

## 4. Agent, edge, runtime and desktop changes

- **Agent (H04/H05):** engine provider `process` (`systemd-run --unit ever-<service>-<process>` as a created user
  `ever-app-<n>` with `MemoryMax`, `CPUQuota`, `ProtectSystem=strict`, `ReadWritePaths=<data dir>`, `PrivateTmp`);
  artefact cache `/var/lib/ever-one/bin/<sha256>`; the responder for `lan.apply`; fact `power` from logind (Linux) or
  the daemon (Windows, macOS); enrolment waits in `pending_approval`; link mode `poll` (phase 4).
- **Edge (H06):** listeners for `*.localhost` on loopback and for `.local` hosts with `issuer-local` certificates; the
  plain-HTTP `/trust` page; PROXY protocol v2 trusted from the host forwarder only; no HSTS on local hosts.
- **Server:** the plugin host skips dormant plugins (routes, schedules, consumers, actions, navigation);
  `GET /v1/instance/info` gains `profile`.
- **Desktop daemon:** owns `HostVm`; forwards 80, 443 and templates' L4 ports to the Linux environment; runs the
  responder on the host; adds and removes the firewall rule and trust entry; listens for the OS's sleep, resume and
  power-source notifications; applies updates in decision 20's order.
- **Installer:** `--profile home`, the `setup` script, binary agent packaging, the root image (`deploy/vm-root/`: a
  minimal distribution with the engine, built reproducibly, its digest signed in the manifest).

## 5. Frontend

`packages/plugins/home`: Home screen, Apps (shelves, one-click, app page: updates, size, data, access, publish),
People, Machines, Backups (wizard), Settings → Reach, Power, Trust. `packages/plugins/idp`: clients. `packages/plugins/
fleets` (phase 4). `apps/desktop/src`: the setup window, sharing the question components of the browser setup.
Budget: home screen chunk ≤ 40 kB gzip; first paint on a phone on the LAN ≤ 1.5 s.

## 6. Tests

- **Unit:** the setup script (every answer combination → plan; property test over resume points); name derivation
  and conflict suffixes; `issuer-local` name constraints; needs resolution; the cause table; grant → binding mapping;
  path-rule compilation; the update state machine; pairwise `sub`; power and battery gating.
- **Integration (real Postgres):** `home.app_install` and `home.app_update` on the H03 fake target with `need-fake`,
  the H15 fake (failing backup, failing restore), `issuer-local`, `lan-fake`, `connectivity` fakes; dormant boot (and
  the standing "remove a plugin, boot green" test); profile switch; the `UpgradeChecks` blocker.
- **Conformance:** `hostvm-conformance` (fake, WSL, libkrun); `LocalNames` (fake, the real responder); the OpenID
  Connect code-flow profile against `idp`; H05's engine conformance on `process`.
- **E2E:** the scripted setup (`--answers`) on `hostvm-fake` + `fire-fake`: install, claim with a passkey (virtual
  authenticator), three apps, one sign-on; the phone scenario; publish outside and the wall; update with rollback
  and restore; pairing; uninstall both ways.
- **Install tests per OS (CI):** Ubuntu 24.04 and Debian 12 in `install-sandbox` on every change; Windows 11 and macOS
  14 nightly on self-hosted runners (signed build, real `hostvm` provider, console served, one app installed).
- **Footprint and load:** `home-footprint` (decision 5, 10-minute idle, fails on +10 %); the home screen with 60
  tiles; `idp` at 50 token requests per second (p99 < 100 ms); a fleet of 200 fake devices (phase 4).

## 7. Phases

| Phase | Content | Exit |
|---|---|---|
| 1 | profile and dormant plugins; Linux home install and the setup script; local names, the local authority, trust page; launcher; one-click with `needs` (database, sso); `idp`; wall, grants, roles | scenarios 2 and 3 on Linux |
| 2 | desktop app, `hostvm-wsl`, `hostvm-krun`, signed installers, updater, uninstall; the inference hand-over | scenario 1 |
| 3 | the update rule, backup wizard, diagnosis, power, publish outside and direct mode, pairing, the `process` engine, the remaining need kinds | scenarios 4–9 |
| 4 | device fleets, poll-only agents, widgets | A-H55-25 |
