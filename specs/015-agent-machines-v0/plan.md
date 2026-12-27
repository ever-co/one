# Plan 015: how the base image and the provisioner v0 are built

Spec: [spec.md](spec.md).

## 1. Order of work

| Step | Contents | Acceptance |
|---|---|---|
| 1 | `deploy/docker/agent-base/**`, `.github/workflows/agent-image.yml` | A3-1…A3-5 (spec §4.1); no Rust |
| 2 | `crates/provisioner-mocks`, the contract additions, `provisioner-hetzner`, `provisioner-proxmox` | A4-1…A4-4 |
| 3 | the provisioner's machines v0 (tables, driver, verbs, export gate, static policy file), `ever-one provision`, `ever-one platform tailscale-policy`, `deploy/tailscale/`, `deploy/provisioner/`, the e2e and the conformance skip list | A4-5…A4-10 |

## 2. Crates and tiers

```text
T1  crates/contracts/provisioner   + export gate (ExportGate, ExportGates, the refusing default), labels/tags (PS §1),
                                     idem_label (PS §3.3), CreateMachine.enroll_toml, redacted UserData
T2  crates/provisioner-mocks       ever-one-provisioner-mocks   deps: axum, tokio, serde_json, time, ulid, rcgen (PVE cert)
                                     lib: HcloudMock, PveMock (spawn → base URL; inspect state; inject faults)
                                     bin: ever-one-provisioner-mocks --hcloud 127.0.0.1:9551 --pve 127.0.0.1:9552
T4  crates/plugins/provisioner-hetzner  deps: plugin-api, provisioner-api, outbound, reqwest, serde_json, sha2, time
                                     dev: provisioner-mocks
T4  crates/plugins/provisioner-proxmox  deps: + rustls (pinned-fingerprint verifier, ring provider)
                                     dev: provisioner-mocks
T4  crates/plugins/provisioner     + migration 20261025100000_machines.sql, src/machines.rs (driver), src/static_policy.rs,
                                     src/tailnet.rs (policy generator, pure)
T5  crates/server                  + `provision` subcommand family (src/provision.rs), `platform tailscale-policy`
                                     dev: provisioner-mocks (e2e)
```

`provisioner-mocks` is a T2 library: the backend plugins and the server only dev-depend on it, so it never
reaches the binary. The tier check allows `T4 -dev-> T2`.

## 3. The backends

- **One HTTP client per target**, built in the factory from `TargetConfig` (`config` + the env names it holds):
  `ever_one_outbound::builder(&MANIFEST, [api_url])` with a 30 s timeout; Proxmox adds
  `use_preconfigured_tls(pinned(fingerprint))`. A missing credential builds a backend whose every call answers
  `Unauthorized` naming the variable (decision 14).
- **Retries** (PS §3.4) live in one helper per backend: retryable errors back off `base_ms × 2ⁿ` (cap
  `cap_ms`, `attempts`), at least the server's reset; defaults 2000 / 60000 / 6, the tests use 1 / 5 / 3.
- **Waiting**: Hetzner polls `/actions/{id}` every `action_poll_ms` (2000); Proxmox polls `tasks/{upid}/status`
  every `task_poll_ms` (2000) and the guest agent's `ping` every `agent_poll_ms` (2000) up to 10 min.
- **Hetzner create** (PS §3.5): `find_by_labels(idem)` → existing server returned as is; else ensure the
  placement group `pg-<tenant10>-<client10>[-n]` (spread, ≤ 10 servers), ensure firewall + sentinel key (cached
  per backend), `POST /servers`, wait for the create action, `change_protection {delete, rebuild}`, read the
  server. Errors per PS §3.4; `uniqueness_error` on the name → look up by idem label, else `InvalidRequest`.
- **Proxmox create** (PS §3.6): VMID = the first free id of `vmid_range` not in the cluster's resources (the
  mock and a real cluster both answer `GET /cluster/resources?type=vm`); a VM in the range already tagged with
  the idem tag is returned as is. Then clone → config → `scsi1` data disk → start → agent ping → `file-write`
  (`/etc/ever-instance-agent/enroll.toml`, mode via the agent's `exec chmod` is not allowed by the role, so the
  image's `ever-agent-enroll.service` fixes the mode; the file is written to a root-only directory).
- **Sentinel key**: an Ed25519 key pair generated with `ring`, public half encoded as OpenSSH
  (`ssh-ed25519 <base64>`), private half dropped (PS §3.5 "nobody keeps its private key").

## 4. Machines v0 (`crates/plugins/provisioner/src/machines.rs`)

```sql
CREATE TABLE p_provisioner.machines (
  machine_id text PRIMARY KEY, caller text NOT NULL, tenant_id text NOT NULL, client_id text,
  instance_id text NOT NULL, labels jsonb NOT NULL, managed boolean NOT NULL, mode text NOT NULL,
  target_id text NOT NULL, backend text NOT NULL, isolation text NOT NULL, size_class text NOT NULL,
  vcpu integer NOT NULL, disk_gb integer NOT NULL, image_version text, provider_server_id text,
  location text, size_name text, ipv4 text, volume_id text, state text NOT NULL,
  group_id text, batch_id text, identity_issued boolean NOT NULL DEFAULT false,
  est_cost_eur_hour numeric(12,6), created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now(), last_running_at timestamptz);
CREATE TABLE p_provisioner.machine_jobs (pjob_id text PRIMARY KEY, caller text NOT NULL, kind text NOT NULL,
  machine_id text, state text NOT NULL, steps jsonb NOT NULL DEFAULT '[]', attempts integer NOT NULL DEFAULT 0,
  last_error text, created_at timestamptz NOT NULL DEFAULT now(), updated_at timestamptz NOT NULL DEFAULT now());
CREATE TABLE p_provisioner.provider_ops (idem_key text PRIMARY KEY, pjob_id text NOT NULL, step text NOT NULL,
  backend text NOT NULL, target_id text NOT NULL, request_hash text NOT NULL, provider_op_id text,
  resource_id text, status text NOT NULL, created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now());
CREATE TABLE p_provisioner.machine_events (seq bigserial PRIMARY KEY, id text NOT NULL UNIQUE, caller text NOT NULL,
  kind text NOT NULL, at timestamptz NOT NULL DEFAULT now(), machine_id text, instance_id text, tenant_id text NOT NULL,
  client_id text, target_id text, pjob_id text, batch_id text, labels jsonb NOT NULL, data jsonb NOT NULL);
CREATE TABLE p_provisioner.batches (batch_id text PRIMARY KEY, caller text NOT NULL, group_id text NOT NULL,
  mode text NOT NULL, created_at timestamptz NOT NULL DEFAULT now());
CREATE TABLE p_provisioner.machine_destroy_audit (audit_id text PRIMARY KEY, caller text NOT NULL,
  caller_subject text, instance_id text NOT NULL, machine_ids text[] NOT NULL, target_id text NOT NULL,
  reason text NOT NULL, mode text NOT NULL, export_id text, approval_refs text[] NOT NULL,
  provider_confirmed_absent boolean NOT NULL, destroyed_at timestamptz NOT NULL DEFAULT now());
```

(+ indexes on `(caller, tenant_id)`, `(caller, instance_id)`, `(caller, group_id)`, `(caller, seq)`.)

- **Admission** (one transaction, inside the existing idempotency wrapper): lock the tenant row, count use
  (machines, running, vCPU), check quota and the global cap, place with per-target counts, insert the rows and
  the `machine.creating` event, answer `202`. The token is moved out of the request into the driver hand-off
  map keyed by `pjob_id` **before** the closure runs and taken by the driver after commit (a replay of the same
  key finds the stored answer and starts nothing).
- **Driver**: `tokio::spawn` per job, holding the tenant's `max_concurrent_provisioning` semaphore permit; each
  step runs outside any transaction (never hold a transaction id across a network call) and
  records itself in a short transaction (`machine_jobs.steps`, `provider_ops`, `machines`, an event).
- **Boot recovery**: `init` lists jobs `running` of kind `machine.provision`: those without a recorded
  `create` step fail with `enrollment_token_lost` (compensation: none, nothing was created); those with it are
  resumed at "wait for running".
- **Events**: `GET /v1/events?after=<seq>&wait=` reads the caller's rows with `seq > after` (long poll in 250 ms
  steps up to `wait`), cursor = the last `seq`.

## 5. Static policy file

`provisioner.static_policy_file` (path) or `provisioner.static_policies` (array); entries validated with the
same `validate_policy` / `TenantQuota::validate` as the API. `init` reconciles inside one transaction per
tenant: ensure tenant, compare stored JSON with the file's, write and audit only on change. A
`p_provisioner.config_managed (caller, tenant_id, scope)` table records which layers the file owns; the API's
`PUT` consults it and answers `409 conflict {reason: config_managed}`.

## 6. `ever-one provision`

`crates/server/src/provision.rs`, a clap subcommand family. All but `verify-target` use
`ever-one-platform-client` with the caller's certificate. `verify-target` assembles nothing: it parses
`ONE_PLUGIN_CONFIG`, finds the target in `provisioner.platform_targets`, builds the backend through the backend
plugin's public `factory()` and prints `verify()`'s report. Token minting uses `rand` (OS RNG) → `etie_` +
base64url(32 bytes) into a new file created with `0600` where the OS supports it.

## 7. Tests

| Layer | What |
|---|---|
| `provisioner-mocks` | the mocks' own behaviour (actions complete, labels select, faults inject) |
| `provisioner-hetzner` / `-proxmox` | every implemented method against the mock; error mapping tables; retries; label/tag rendering; fingerprint refusal; `runtime=pending` images never resolve |
| `provisioner` (unit) | user-data rendering + size limits; static-policy parsing; the tailnet generator |
| `e2e::platform` (real Postgres) | the conformance suite with the backends on the mocks; machines v0 (create → running, batch, stop/start, gate refusals, `destroy_now`, audit row, token scan); boot recovery; static policy; the CLI against the listener |
| image | `validate.sh` in CI (`packer fmt/validate`, `shellcheck`, lock + goss parse); `acceptance.sh --self-test` |

## 8. Rollback

Each step reverts cleanly. The migration only adds tables to `p_provisioner`; an unused table is harmless. Without a
platform listener and an enabled backend, nothing of this runs.
