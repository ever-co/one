# Spec 015: Agent machines v0 — the base image and the Hetzner / Proxmox backends

**Parents:**
- [`provisioning-spec.md`](../ever-one-platform/specs/provisioning-spec.md) (PS) §0 (A3–A13), §1 (names, labels,
  tags), §2A.3 (the routes this spec makes real), §2B, §2C (targets, `TargetSpec`, `VerifyReport`, probes), §3.1
  (the trait), §3.2 (method semantics), §3.3 (idempotency), §3.4 (errors), §3.5 (`provisioner-hetzner`), §3.6
  (`provisioner-proxmox`), §4 (the base image), §5 (cloud-init, Proxmox delivery), §6.1–§6.3 (tailnet tags, ACL,
  egress sets), §7.0–§7.3 (who runs which step; `machine.provision`), §7.8 (destroy; the audit row), §9.1–§9.2 (sizes,
  quotas), §11, §12 (AT-01, AT-08, AT-10, AT-13, AT-14, AT-16, AT-19, AT-29);
- [`instance-agent-spec.md`](../ever-one-platform/specs/instance-agent-spec.md) (IA) §0A.3 (what Ever One provides on
  the machine), §2.2–§2.4 (binary, `enroll.toml`, systemd units), §3.1–§3.3 (enrollment), §11 (VM profile:
  network, egress, users, filesystem, environment, hardening);
- [spec 014](../014-ever-one-platform-api/spec.md) (the scaffold, the Provisioner API, the conformance suite and its
  eight lifecycle skips);
- constitution I (everything is a plugin; a fake beside every provider), II (permissive licences), VI–VIII, XII.

---

## 1. What this adds

| Piece | Kind (tier) | What it is | Part |
|---|---|---|---|
| `deploy/docker/agent-base/` | image source | the base image `ever-agent-base-YYYY.MM[.N]` (PS §4): `versions.lock.toml` with real pins, the Packer templates for **Hetzner** (`hcloud`) and **Proxmox** (`proxmox-clone`), the build scripts `00`–`90`, the files they install (nftables, unbound, auditd, sysctl, systemd units, polkit, sudoers, AppArmor, Vector), the image tests `tests/goss.yaml` (IT-01…IT-18), `validate.sh` and the **acceptance script** `acceptance.sh` | base image |
| `.github/workflows/agent-image.yml` | CI | **validate** on every change (`packer fmt -check`, `packer validate`, `shellcheck`, the lock and goss documents parse); **build** only on a manual dispatch or the monthly cron *and* only when the build is enabled (repository variable + secrets, decision 8) | base image |
| `crates/provisioner-mocks` (`ever-one-provisioner-mocks`) | library + binary (T2) | in-memory **Hetzner Cloud API** and **Proxmox VE API** doubles (axum) with actions/tasks, labels, errors, rate limits and a guest agent, embeddable in tests or run standalone (`ever-one-provisioner-mocks`) | provisioner v0 |
| `crates/plugins/provisioner-hetzner` | plugin (T4) | the Hetzner backend (PS §3.5): every trait method that has a Hetzner API, the firewall `ever-agent-default`, the sentinel key, placement groups, labels, `/pricing` | provisioner v0 |
| `crates/plugins/provisioner-proxmox` | plugin (T4) | the Proxmox VE backend (PS §3.6): clone from the pool's template, VMID range, SMBIOS binding, guest-agent delivery of `enroll.toml`, security group `ever-agent`, pinned TLS fingerprint, rate card | provisioner v0 |
| `crates/contracts/provisioner` | contract (T1) | additions: the **export gate** (`ExportGate`, refusing default), `CreateMachine.enroll_toml`, redacted `UserData`, label/tag helpers (PS §1), `idem_label()` (PS §3.3) | provisioner v0 |
| `crates/plugins/provisioner` | plugin (T4) | **machines v0**: `machines`, `machine_jobs`, `provider_ops`, `machine_events`, `batches`, `machine_destroy_audit`; the in-process **machine driver** (`machine.provision`, `:start`, `:stop`, `:destroy`); the static per-tenant target policy file; quota use counted from machines | provisioner v0 |
| `crates/server` | binary (T5) | `ever-one provision …` (the operator CLI) and `ever-one platform tailscale-policy` | provisioner v0 |
| `deploy/tailscale/` | config | `providers.json` (one entry per tenant) and the generated `policy.hujson` (PS §6.2), golden-tested | provisioner v0 |
| `deploy/provisioner/` | config | `targets.example.json` (the hosted platform targets) and `tenant-policies.example.json` (the static policy file) | provisioner v0 |

Nothing in this spec creates a server, VM, snapshot, volume, project, pool or cloud resource anywhere: every test
runs against the mocks, and the image templates are validated, never built.

---

## 2. Decisions

### 2.1 The base image

1. **Where and what.** `deploy/docker/agent-base/` exactly as PS §4.1, in v0 with two formats: `hetzner.pkr.hcl` (Packer
   `hcloud` builder, location `fsn1`, server type `cpx31`, snapshot labelled `one.ever.co/role=agent-image`,
   `one.ever.co/image-family=ever-agent-base`, `one.ever.co/image-version=<YYYY.MM[.N]>`, `one.ever.co/channel=canary`)
   and `proxmox.pkr.hcl` (Packer `proxmox-clone` from an Ubuntu 26.04 cloud-image template in the pool `ever-agents`,
   output template VMID in `6900–6999`, tags `ever-agent;img-<yyyy-mm[-n]>;channel-canary`). The **qcow2**, **OCI**
   (`sandbox` pods) and **KubeVirt containerDisk** formats of PS §4.1 are **spec 020** (image pipeline v1); the scripts
   are written so those templates reuse them unchanged (every kernel/boot step is guarded by `AGENT_IMAGE_FORMAT`).
2. **Base OS** Ubuntu **26.04 LTS** (PS A3). The Hetzner template takes `base_image = "ubuntu-26.04"`; if Hetzner does
   not offer it the variable takes `ubuntu-24.04` and `00-base.sh` runs `do-release-upgrade -d` (the A3 fallback),
   selected by `-var base_upgrade=true`.
3. **Pins are real** (`versions.lock.toml`, PS §4.2): every version was public for **≥ 7 days** when it was pinned and
   carries its checksum — npm packages their registry `integrity` (sha512), tarballs and `.deb`s a sha256, OpenHands a
   **digest**. The four runtimes (Claude Code CLI, the Claude Agent SDK for the `ever-cc-bridge` driver, Codex, OpenClaw
   ≥ 2026.10.6, OpenHands by digest) are installed **and enabled** in `/etc/ever-instance-agent/runtimes.json`;
   `ever_zero` is a reserved, commented slot (IA §6.10). A pin changes only by pull request (the CI validate job
   re-parses the lock).
4. **The runtime binary is spec 016's.** Until `ever-instance-agent` has a release, the lock's `[ever] instance_agent`
   version starts with `pending`. `60-ever-binaries.sh` **refuses** to build with a pending runtime unless `-var
   allow_pending_runtime=true`; such an image is labelled `one.ever.co/runtime=pending`, its IT-04 is reported
   `skipped`, and `resolve_image` (both backends) **never** selects an image with that label, so it can never reach a
   machine of a tenant. A release of the runtime (spec 016) sets the version, URL, sha256 and cosign identity.
5. **Users, units, filesystem, hardening** are PS §4.4 and §4.6 with IA §2.4 and §11 as the authority on units and
   users: the supervisor runs as `ever-agent` (990), the proxy as `ever-egress` (991),
   runtimes as `agent`; root only in the oneshots `ever-agent-enroll`, `ever-srv-unlock`, `ever-nft`, rollback;
   `/srv` is the LUKS volume opened by `ever-srv-unlock.service` (no `/etc/crypttab`); `openssh-server` purged;
   `ufw` deny incoming; nftables `inet ever_egress` + unbound (allowlisted names only) + the CONNECT proxy unit;
   metadata `169.254.169.254` reachable by root only; auditd `ever.rules` (the six keys of PS §4.6); AppArmor
   enforce with profiles for `rootlesskit`, Chromium and `ever-instance-agent`; the IT-13 sysctls plus
   `ptrace_scope=2`, `hidepid=2`, `rp_filter`, no redirects; `/tmp` tmpfs `nodev,nosuid`; `systemd-coredump`
   `Storage=none`; root locked; cloud-init limited to `write_files`, `runcmd`, `growpart`, `resizefs`,
   `set_hostname`. The base allowlist `egress-base.txt` is PS §6.3's `github`, `registries` and `time` sets.
6. **Trust anchors.** The image bakes `/etc/ever-instance-agent/trust/` from build variables: the Instance CA chain
   (Ever One), the controller's enrollment-response and egress-policy public keys and the release-signing key
   (Ever Ops', public halves only). Until those exist the build takes placeholder files only with
   `allow_pending_runtime` (the same never-stable label).
7. **Image tests.** `tests/goss.yaml` encodes IT-01…IT-18 (PS §4.5) for goss (Apache-2.0), run by the last Packer
   provisioner and again by `acceptance.sh` on a booted machine. IT-04 (runtime version) and IT-15 (Playwright
   inside rootless Docker) need the runtime and network and are marked with the goss `skip` attribute when the
   image is `runtime=pending`.
8. **CI validates; it builds only when asked.** `validate.sh` runs `packer init`, `packer fmt -check -recursive`,
   `packer validate` of both templates with placeholder variables (no API is called), `shellcheck` of every script, and
   parses `versions.lock.toml` and `goss.yaml`. CI runs it on every change to the directory. The **build** job exists
   but runs only when the repository variable `AGENT_IMAGE_BUILD=enabled` **and** the backend's secrets are set;
   otherwise it prints a notice and exits green. Every build artefact is signed with cosign (keyless) in that job; the
   full pipeline (formats, drift check, catalogue, promotion) is spec 020.
9. **Packer's licence.** Packer ≥ 1.10 is BUSL-1.1. It is a **build tool** run by CI and by an operator, not a
   dependency: nothing of it is linked into Ever One or installed into an image, and the Packer plugins used
   (`hcloud`, `proxmox`) are MPL-2.0. Constitution II governs the product path (crates, npm packages, the image's
   contents), which stays MIT/Apache. §2.10 #1 records the choice; every step lives in the shell scripts, so a
   non-Packer driver (Packer 1.9.5 under MPL-2.0, or a scripted `hcloud`/`pvesh` build) can replace the two templates
   without touching them.

### 2.2 The backends

10. **One trait, two real backends.** `provisioner-hetzner` and `provisioner-proxmox` implement
    `ever_one_provisioner_api::Provisioner` (PS §3.1) and list what they implement in
    `BackendRegistration::implemented`; anything they cannot do yet still answers `NotImplemented` (→ `501`), and
    what a backend can never do answers `Unsupported` (`InPlace` restore on Hetzner).

    | Trait method | Hetzner (PS §3.5) | Proxmox (PS §3.6) |
    |---|---|---|
    | `resolve_image` | snapshots by label (`role=agent-image`, family, version or `channel`), newest; refuses `runtime=pending` | the pool's templates (`template=1`) tagged `img-…`/`channel-…`, newest VMID; refuses a `runtime-pending` tag |
    | `create` | placement group, `POST /servers` (labels, user-data, sentinel key, firewall, volumes, `automount:false`), delete + rebuild protection; idempotent by the `one.ever.co/idem` label (PS §3.3) | VMID from the target's range, `clone` (full, pool, storage, node with most free RAM) → wait UPID → `config` (cores, memory, `net0` on the VNet with `firewall=1`, `ipconfig0`, SMBIOS serial = instance id, tags, `ever-agent:` description, agent, `protection:1`) → data disk → start → guest agent → `file-write` of `enroll.toml` (PS §5.3); idempotent by the VMID + tag |
    | `start` / `stop` / `wait` / `status` | `poweron` / `shutdown` / `poweroff`; poll `/actions/{id}`; `GET /servers/{id}` | `status/start` / `status/shutdown` / `status/stop`; poll `tasks/{upid}/status`; `cluster/resources` + `status/current` |
    | `destroy` | protection off → `DELETE` → GET until 404 (`provider_confirmed_absent`) | protection off → stop → `DELETE …?purge=1&destroy-unreferenced-disks=1` → GET until absent |
    | `attach_volume` | create (`format:null`, `automount:false`, protected), attach, detach, move = detach + attach | `scsi1` on the target storage, `move_disk` to another VMID, detach (kept as `unused0`) |
    | `isolate_network` | `Allowlisted`: attach `ever-agent-default`; `DenyAll`: the label `one.ever.co/network=denyall` moves the server from `ever-agent-default` (applied to `role=agent-instance,network=allowlisted`) to `ever-agent-denyall`, which carries **one outbound rule to TEST-NET-1 `192.0.2.1:9`** — an empty Hetzner firewall allows all outbound, so "no rules" would deny nothing; both firewalls' rules and `apply_to` are reconciled on every use and the call waits until exactly the right one is applied; `Quarantine`: the tag swap is the tailnet's (spec 018), the firewall stays — the backend answers `Ok` | `Allowlisted`: NIC firewall on with the group `ever-agent`; `DenyAll`: VM firewall `policy_in/out = DROP` with no group **and `link_down=1` on `net0`** (a policy change leaves established connections alive); `Quarantine`: as Hetzner |
    | `deliver_enrollment` | `NotImplemented`: Tailscale SSH as the break-glass identity needs the tailnet (specs 016 and 018) | guest agent `file-write` of a fresh `enroll.toml` (`:rejoin`) |
    | `snapshot` / `restore` / `resize` | `create_image` (`root` / `forensic`); new machine from a snapshot; `InPlace` → `Unsupported`; `change_type` (off only) / volume grow | `qm snapshot` (`vmstate:0`); `rollback` / clone from a snapshot; `config {cores, memory}` / `resize scsi1` (grow only) |
    | `find_by_labels` | servers, volumes, images, placement groups by `label_selector` (paginated) | the pool's members whose `ever-agent:` description carries the labels |
    | `capacity` | `/server_types`, `/datacenters` (`available`), own server count vs `project_server_limit` | node free RAM, the target's `max_concurrent_vms` vs the pool's running VMs |
    | `verify` | PS §2C probes: reachable (`/locations`), read+write (create/delete a `verify-probe` placement group), firewall present or creatable, locations offer the §9.1 types | reachable with the pinned fingerprint; pool, storage, VNet usable; a VM outside the pool → 403 (negative probe); SDN zone, VNet, group `ever-agent` present. The AT-10 probe VM is listed as a required check reported **not run** (`ok: false`, "AT-10 runs from `acceptance.sh`"), so a platform target's report stays honest until an operator runs it |
    | `price` | `GET /pricing` (server type per location, volume per GB-month, primary IPv4), cached ≤ 1 h | the target's rate card (`price_ref: "rate_card"`) |

11. **Labels and tags are PS §1, computed once** in the contract crate (`labels::machine_labels`) from the
    machine row and the caller's labels: `one.ever.co/{managed-by, caller, env, role, instance, machine, target,
    tenant, client, mode, managed, isolation, image-version, cost-center, idem}` and `one.ever.co/l-<key>` per
    caller label. Values that do not fit a backend's charset are shortened to a stable hash
    (`h-<first 16 hex of sha256>`), never dropped. Proxmox gets the PS §1 tags (`ever-agent`, `env-…`, `ins-…`,
    `prv-…`, `cus-…`, `tme-…`, `tgt-…`, `img-…`) and the full set as one `ever-agent:{…}` JSON line in the VM
    description. Names: hostname and Hetzner server name `ag-<short10>`, data volume `agv-<short10>` (`short10` =
    the last 10 alphanumerics of the instance id, lowercased).
12. **Idempotency inside a backend** (PS §3.3): the plugins have no database, so `create`, `attach_volume`
    (create) and `snapshot` first look for a resource labelled `one.ever.co/idem=<first 26 chars of
    base32(sha256(key))>` (Proxmox: the reserved VMID with that tag) and return it in its current state; the
    provisioner's `provider_ops` row (decision 17) records each step's key, request hash and provider ids.
    Same key + a different request → `IdempotencyMismatch`.
13. **Errors** map exactly as PS §3.4's table (Hetzner `error.code`, Proxmox status and message); `429` reads
    `RateLimit-Reset` / `Retry-After`. Retries inside one call follow PS §3.4 (2 s × 2ⁿ, cap 60 s, 6 attempts;
    configurable so tests run in milliseconds).
14. **Credentials are referenced by name** (constitution I, least privilege): a target's `config` names the
    environment variables that hold its secret (`token_env`, default `ONE_HETZNER_TOKEN`; `token_id_env` /
    `token_secret_env` / `tls_fingerprint_env`, defaults `ONE_PROXMOX_TOKEN_ID` / `ONE_PROXMOX_TOKEN_SECRET` /
    `ONE_PROXMOX_TLS_FINGERPRINT`), read with `ever_one_plugin_api::env::operator_named`; in the hosted deployment
    they come from OpenBao `kv/ever-one/<env>/worker/{hetzner,proxmox}` through ESO (PS §3.5, §3.6). A target
    without its credential **registers but refuses** every call with `502 target_unauthorized` naming the variable.
    Outbound hosts: `api.hetzner.cloud` in the manifest plus each target's configured `api_url` (the
    `ever-one-outbound` allow-list); the Proxmox API host is always operator-configured.
15. **Proxmox TLS is pinned** (PS §3.6 `TLS_FINGERPRINT`): the client trusts exactly the configured SHA-256
    fingerprint of the cluster certificate (a rustls verifier over the `ring` provider), never the system roots
    and never "accept invalid"; a mismatch is `Unauthorized` (`502 target_unauthorized`, pages security).
16. **Mocks are the second provider** (constitution I): `ever-one-provisioner-mocks` serves the subset of the
    Hetzner Cloud API v1 and the Proxmox VE API the backends call, with their real shapes and error bodies,
    actions/tasks that complete after a configurable delay, label selectors, protection, rate limits, injected
    faults (a 429, a 5xx, a locked server, a capacity error) and a guest agent that records `file-write`s. Each
    backend's tests run its whole surface against its mock; the e2e runs the conformance suite against the real
    service with the Hetzner backend on the mock.

### 2.3 Machines v0 in the provisioner (spec 018 completes them)

17. **Tables** (`p_provisioner`, migration `20261025100000_machines.sql`): `machines` (the `MachineView` row, with
    `caller`, `group_id`, `batch_id`, `vcpu`, `ipv4`, `last_running_at`, `identity_issued`), `machine_jobs`
    (`pjob_…`, kind, state, steps JSON, attempts, last error), `provider_ops` (PS §3.3: `idem_key` PK, job, step,
    backend, target, request hash, provider op id, resource id, status), `machine_events` (the PS §2A.4 envelope
    with a `bigserial` cursor), `batches`, and `machine_destroy_audit` (PS §7.8 D6). Every row is caller-scoped.
18. **The machine driver runs in the provisioner's process.** A request is admitted in one transaction (quota,
    policy, placement, the `machines` row in `creating`, the `machine_jobs` row, the `machine.creating` event,
    the idempotent answer `202 {machine_id, pjob_id, state: creating}`); after commit the driver task runs the
    backend steps and records each one. **The enrollment token never touches the database** (PS §2A.3): it is
    handed to the driver task in memory, rendered into user-data / `enroll.toml` and dropped. A process that dies
    before the backend's `create` returned therefore cannot finish that job: on the next boot the provisioner
    marks such a job `failed` with code `enrollment_token_lost` (`machine.failed`), and the caller retries with a
    fresh token (Ever Ops mints one per attempt anyway, PS §7.3 P2). Jobs past `create` are resumed (wait for
    `running`). Spec 018 moves the driver onto the durable job queue with the same token rule.
19. **The steps v0 runs** of PS §7.3 (`machine.provision`), in order: **P1** admit (above); **P3** the data volume
    (`CreateMachine.data_volume`, so both backends create it inside `create` — Hetzner as a `volumes` entry of `POST
    /servers`, Proxmox as `scsi1` — and a retry of `create` never makes a second one); **P4** `create()` with the
    user-data of PS §5.1 rendered from the `MachineSpec` and the caller's registered enrollment base
    (`provisioner.callers.<caller>.runtime_api_public_url`, default `https://ops-instance.ever.co`), then wait for
    `Running` (≤ 180 s); **P5** record `provider_server_id`, location, IPv4 → state `running`, event `machine.running
    {provider_server_id, ipv4}`. **Not in v0** (each a named gap, never faked): P3's OpenBao role and keys and P6's
    Tailscale key (spec 018: they need the installation's OpenBao and Tailscale OAuth client), P7's identity issuance
    (`:issue-identity` → `501`, spec 018), and therefore `machine.identity_issued` and `machine.ready`. Compensation
    after a failure past P4 (PS §7.3): `destroy(reason: ProvisionFailed)` of the machine and the volume (no workspace
    ever existed, so no export and no approval), `machine.failed {step, code}`; `keep_failed_machines` (default `false`;
    PS §7.3) keeps them for debugging.
20. **Verbs v0** (everything else of PS §2A.3 stays routed and answers `501 not_implemented` naming the work that
    adds it):

    | Verb | v0 |
    |---|---|
    | `GET /v1/machines/{id}`, `GET /v1/machines?…` (instance, tenant, client, group, label, state, target) | real |
    | `POST /v1/machines`, `POST /v1/batches`, `GET /v1/batches/{id}` | real (P1–P5; batches per PS §7.10: admitted as a whole, `same_target`, `best_effort` default, `all_or_nothing` compensates the others) |
    | `POST …:start`, `…:stop` | real (backend `start` / `stop`, graceful then force; `machine.started` / `machine.stopped`) |
    | `POST …:hibernate` | the export gate (decision 22) checks `export_id` first: with the default gate every VM-backend hibernate answers **`423 protected {reason: export_not_verified}`** and nothing is touched; the hibernate itself is spec 018's |
    | `POST …:destroy` | `mode: archive` → the export gate (default: `423 export_not_verified`); `mode: destroy_now` → only for what never held a workspace: `provision_failed` on a `failed` machine that never ran (`reached_running_at` unset; a machine that ran may have enrolled with its caller, whatever Ever One knows of its identity → `423 export_not_verified`), or `eval_runner` on an `eval` machine; in `prod` the PS §3.2 approval rule (two distinct `approval_refs` for an archive destroy) is checked before the gate; every destroy writes `machine_destroy_audit` and emits `machine.destroyed` once the backend confirmed absence |
    | `GET /v1/jobs/{id}`, `GET /v1/events?after=&wait=` | real (events by cursor, long poll ≤ 30 s, caller-scoped) |
    | `:issue-identity`, `:renew-identity`, `:rotate-identity`, `:revoke`, `:rejoin`, `:resume`, `:upgrade-image`, `:cutover`, `:resize`, `:snapshot`, `:quarantine`, `PUT …/egress`, exports, `:handover`, `:wipe`, legal hold, cost statements, tenant-owned targets | `501 not_implemented`, the problem naming the work that adds the verb (specs 016, 018 and 019; tenant-owned targets later) |

21. **Quota use is counted, not assumed** (PS §9.2): `used.machines` = the tenant's non-deleted machines,
    `used.running` / `used.vcpu` = those `creating` or `running`; admission adds the request (a batch adds every
    member) before any backend call; the installation cap counts every caller's non-deleted machines;
    `max_concurrent_provisioning` queues the tenant's driver tasks (a semaphore per tenant; a batch runs in waves,
    PS §7.10). The spec 014 engine also refuses a request that would put the tenant over `max_concurrent_provisioning`
    (a batch counts once), so the semaphore orders the admitted members. Target `limits` count that target's machines
    (PS §2C step 2).

### 2.4 Export before destroy (spec 019 owns the flow)

22. **`ExportGate`** (contract crate) answers one question: *is `export_id` a verified export of this instance,
    newer than its last running period?* (PS §3.2, §7.4 H0, §7.8 D6). The provisioner consults
    the gate registered in the `ExportGates` slot; **the default gate refuses** with `Protected(export_not_verified)`
    and says that export verification is spec 019's. Hence in v0 **no machine that ever held (or could hold) a client
    workspace can be hibernated or archive-destroyed** by any caller; only `destroy_now` for a never-enrolled
    machine (decision 20) deletes anything, and every destroy leaves a `machine_destroy_audit` row with the
    reason, mode, approvals, caller and subject, export id (if any) and `provider_confirmed_absent`. Spec 019
    registers the real gate (full stream-decrypt verification) without changing the provisioner.

### 2.5 Static per-tenant target policy (until the policy admin API)

23. **A config file the installation owns.** `provisioner.static_policy_file` (or the inline
    `provisioner.static_policies`) lists `{caller, tenant_id, quota?, policy, clients?: {<client_id>: policy}}`
    entries (`deploy/provisioner/tenant-policies.example.json`). At boot the provisioner validates every entry like
    an API write (a bad file fails the boot by name) and reconciles it into the same tables the API uses, with
    the audit subject `static-policy-file` and a version bump only when the content changed. A tenant (or client)
    layer that comes from the file is **config-managed**: the API's `PUT` of that layer answers
    `409 conflict {reason: config_managed}`; layers the file does not name stay API-writable. A later policy admin
    API (with tenant-owned targets) replaces the file; removing an entry from the file hands its layer back to the API (the stored version
    stays).

### 2.6 `ever-one provision`

24. **An operator CLI over the Provisioner API** — one door, so quotas, policy, idempotency, audit and the export
    gate apply to operators exactly as to Ever Ops. It authenticates as a registered caller with a client
    certificate (`--url`, `--cert`, `--key`, `--ca`, or `ONE_PROVISION_URL` / `_CERT` / `_KEY` / `_CA`; for
    development `ever-one platform dev-ca --callers ever-one-ops`). Subcommands:

    | Command | Does |
    |---|---|
    | `provision create --tenant <id> --client <slug> --agent <slug> --tier engineer\|senior\|lead\|specialist [--backend auto\|hetzner\|proxmox] [--target <id>] [--size …] [--residency eu] [--mode production\|trial\|eval] [--automated] [--team-engagement <id>] [--engagement <id>] [--image-version …] [--disk-gb 80] [--token-file <f> \| --mint-token <f>] [--wait 10m] [--dry-run] [--ledger <csv>]` | mints the instance id (`ins_<ULID>`); takes the enrollment token from a file the controller minted, or mints one into a new `0600` file and prints only its SHA-256 (the token is never a flag, never printed); `--dry-run` answers `GET /v1/capacity`; otherwise posts the `MachineSpec`, waits for `running` and prints the `MachineView` JSON (PS §11.1's output shape); appends to the git-ignored ledger. Exit codes PS §11.1: `0` running, `2` validation/policy/quota, `3` backend error (`machine.failed`), `4` timeout |
    | `provision status <machine>` · `list [--tenant] [--instance] [--group] [--state]` · `events [--after]` · `job <pjob>` | reads |
    | `provision stop <machine> [--force]` · `start <machine>` | lifecycle |
    | `provision destroy <machine> --mode archive\|destroy-now --reason … --approval <ref>… [--export <id>] [--yes]` | asks for confirmation unless `--yes`; refuses without at least one `--approval`; the server's export gate decides (archive is refused while only the default gate is registered) |
    | `provision verify-target <target_id>` | **in-process, staff only**: builds the target's backend from this installation's `ONE_PLUGIN_CONFIG` and the credentials in the environment and prints the `VerifyReport` (PS §2C) |

    The `enrolled → smoke eval` half of PS §11.1 (Tailscale key in user-data, LUKS over SSH, release install,
    `doctor`) is **not** reproduced: enrollment is the runtime's (spec 016) through its controller (PS §5.4), so no
    Tailscale key is put in user-data.

### 2.7 Tailscale ACL templates

25. `deploy/tailscale/providers.json` (one entry per tenant: `short10`, `direct_ssh`, `operators[]`; PS §6.2 names
    `providers.toml` — JSON avoids a new parser dependency) and `deploy/tailscale/policy.hujson`, **generated** by
    `ever-one platform tailscale-policy` from the fixed groups, tag owners, ACLs, SSH rules and tests of PS §6.2 plus
    one block per tenant (tag owner, `group:ops-p-<short10>` with SSH accept/check rules when `direct_ssh`, and the
    cross-tenant isolation test). A golden test fails when the checked-in policy differs from the generator
    (`UPDATE_GOLDEN=1` rewrites); applying it to a tailnet (the Tailscale API runs the policy's `tests`) is an
    operator step, later a CI job.

### 2.8 Conformance (spec 014 decision 20)

26. The e2e configures the real service with `provisioner-hetzner` on the Hetzner mock (`conf-hetzner-eu`) and
    the Proxmox backend on the Proxmox mock (`conf-pve`). With machines v0, **four of the eight lifecycle cases
    pass** — `lifecycle.create_is_idempotent`, `lifecycle.quota_counts_machines`, `lifecycle.batch_fan_out`,
    `lifecycle.hibernate_needs_an_export` — and leave `ALLOWED_SKIPS`. Four stay skipped, each answered by a
    `501` that names the missing piece: `lifecycle.machine_create_run_destroy` (it runs create → running → caller
    isolation → listing, then skips at `:issue-identity`: spec 018; its export steps are spec 019),
    `lifecycle.cost_report_and_statement` (spec 018's cost accrual), `lifecycle.tenant_owned_target` (tenant-owned
    targets, later work), `lifecycle.inference_registration_and_kill` (spec 017 and the inference gateway v1).

### 2.9 Names

27. Plugin ids, crate names, labels, tags, the firewall `ever-agent-default`, the pool `ever-agents`, the image
    family `ever-agent-base`, users and paths keep the PS names (spec 014 decision 5). New: the operator caller `ever-one-ops`, the denylist firewall `ever-agent-denyall`
    (PS §3.1 names it), the label `one.ever.co/runtime=pending`, the event code `enrollment_token_lost`, the
    conflict reason `config_managed`.

### 2.10 Settled choices

| # | Topic | Choice | Where |
|---|---|---|---|
| 1 | Packer's licence (BUSL-1.1 since 1.10) | used as a build tool only (nothing linked or shipped); the scripts carry every step so it can be swapped | decision 9 |
| 2 | Image formats in v0 | Hetzner snapshot + Proxmox template; qcow2, OCI and containerDisk with spec 020 | decision 1 |
| 3 | An image without the runtime binary | never selectable (`runtime=pending`), built only with an explicit flag | decision 4 |
| 4 | The enrollment token and a crash before `create` | the job fails with `enrollment_token_lost`; the caller retries with a fresh token (the token is never stored) | decision 18 |
| 5 | Static policy and the API | file-named layers are config-managed (`409 config_managed`); the rest stays API-writable | decision 23 |
| 6 | How operators provision | through the Provisioner API with an `ever-one-ops` caller certificate; enrollment is spec 016's | decision 24 |
| 7 | `providers.toml` (PS §6.2) | `providers.json` (no new parser) | decision 25 |
| 8 | The Proxmox AT-10 probe VM in `verify()` | reported as a required check "not run" until an operator runs `acceptance.sh` on the target's pool | decision 10 |
| 9 | Hetzner `deliver_enrollment` (`:rejoin`) | `501` until the tailnet exists (specs 016 and 018) | decision 10 |
| 10 | Server name collisions (an upgrade creates a second machine for one instance) | `ag-<short10>` as PS §1; a clash on create resolves by the idem label, else `invalid_request`; `:upgrade-image` (later work) adds a suffix | decision 11 |
| 11 | Licences of what the image installs | Claude Code / the Agent SDK (Anthropic's commercial terms), Codex (Apache-2.0), OpenClaw, OpenHands (MIT, by digest) and `ever-works-node` (AGPL-3.0) are separate programs installed into the image and run as processes; nothing is linked into Ever One, whose own dependencies stay MIT/Apache (`cargo deny`) | decision 3 |
| 12 | `enroll.toml` written by the Proxmox guest agent may be `0644` (PS §5.3) | first boot: written before any harness runs, single-use 15-minute token bound to the SMBIOS serial; a `:rejoin` on a running VM is hardened by spec 016 (the instance agent consumes and deletes the file; `/etc/ever-instance-agent` root-only once the agent's user layout is final) | decision 10 |
| 13 | `all_or_nothing` batches in v0 | when a member fails, members still being created stop and are compensated (they never ran); a member already `running` may have enrolled, so an `eval` one is compensated and any other is powered off and left `stopped` for its caller (archive or start it). A member's move to `running` and the abort both lock the batch row, so none turns `running` unseen | decision 20 |
| 14 | Whose jobs and static layers an installation touches | recovery (at boot, then every minute) claims only the jobs of callers registered in `provisioner.callers` whose lease ran out — a live job renews its lease every 30 s, so another replica never takes it — and the static policy file manages only those callers' layers | decisions 18, 23 |
| 15 | Machines per instance in v0 | one machine that is neither `deleted` nor `failed` per `(caller, instance)` (`409 conflict {reason: instance_has_machine}`); the second machine of `:upgrade-image` is later work. Hostnames and volume names use `short10` of the instance id, so two instances ending in the same 10 characters collide on a backend (`invalid_request`) | decisions 11, 20 |
| 16 | `max_machine_eur_month` | enforced at admission where the target's cost model prices the machine (a rate card); a provider-priced target is checked once the provisioner asks the backend's `price()` (spec 018) | decision 21 |
| 17 | `approval_refs` | free text the caller vouches for (two distinct ones in prod), recorded in the audit row; verifying them against an approvals service is later work | decision 20 |

---

## 3. Plugin surface

| Plugin | Capabilities | Outbound hosts | Env (by name, from config) | Schema |
|---|---|---|---|---|
| `provisioner` | `DbOwnSchema`, `PlatformApi` | none | none | `p_provisioner` (+ the v0 tables) |
| `provisioner-hetzner` | `HttpOutbound`, `SecretsRead` | `api.hetzner.cloud` + each target's `api_url` | `ONE_HETZNER_TOKEN` (default `token_env`) | none |
| `provisioner-proxmox` | `HttpOutbound`, `SecretsRead` | each target's `api_url` (operator-configured) | `ONE_PROXMOX_TOKEN_ID`, `ONE_PROXMOX_TOKEN_SECRET`, `ONE_PROXMOX_TLS_FINGERPRINT` (defaults) | none |

Backend settings move from `{"enabled": true}` to `{"enabled": true, "retry": {…}, "action_poll_ms": 2000}`
plus per-target settings inside each `provisioner.platform_targets[].config` (PS §2C `TargetSpec.config`):
Hetzner `{api_url?, token_env?, firewall_name?, denyall_firewall_name?, sentinel_ssh_key?, enable_ipv4?,
enable_ipv6?, placement?, project_server_limit?, size_map?, env}`; Proxmox `{api_url, token_id_env?,
token_secret_env?, tls_fingerprint_env?, pool?, vmid_range?, templates_vmid_range?, storage?, sdn_zone?, vnet?,
nodes?, excluded_nodes?, max_concurrent_vms?, env}`.

---

## 4. Acceptance criteria

### 4.1 Base image

| # | Criterion | Proof |
|---|---|---|
| A3-1 | `deploy/docker/agent-base/` holds the PS §4.1 layout for the Hetzner and Proxmox formats; `versions.lock.toml` pins every PS §4.2 item with a checksum, each version public ≥ 7 days | the files; the lock's dates |
| A3-2 | `packer fmt -check` and `packer validate` pass for both templates; `shellcheck` passes for every script; the lock and `goss.yaml` parse | `validate.sh` output; CI `agent-image / validate` |
| A3-3 | The image's users, units, filesystem and hardening are PS §4.4 / §4.6 and IA §2.4 / §11 (one line each in the README's coverage table) | review + `goss.yaml` (IT-01…IT-18) |
| A3-4 | A build without the runtime binary is refused unless explicitly allowed, and such an image is never selectable | `60-ever-binaries.sh`; the backends' `resolve_image` tests |
| A3-5 | `acceptance.sh` runs IT-01…IT-18 plus AT-04/AT-10 checks on a booted machine and prints a JSON report | the script; its `--self-test` against a local fixture |
| A3-L (live) | the image builds on Hetzner and Proxmox, boots, and `acceptance.sh` is green | a live run against cloud resources, outside this spec |

### 4.2 Provisioner v0

| # | Criterion | Proof |
|---|---|---|
| A4-1 | The Hetzner backend implements the PS §3.5 calls and the Proxmox backend the PS §3.6 calls (decision 10), each tested against its mock: create (with idempotent retry), status, start/stop, destroy with confirmed absence, volumes, network modes, image resolution, capacity, price, verify | crate tests |
| A4-2 | Every Hetzner and Proxmox error of PS §3.4 maps to its `ProvisionError`, and `retryable()` is exactly PS's set; rate limits honour the reset header | crate tests |
| A4-3 | Labels/tags are PS §1's on every resource; user-data is PS §5.1's document; the token appears in no log, row, event or `GET` (AT-19's scan on the e2e database) | crate + e2e tests |
| A4-4 | Proxmox refuses a certificate whose fingerprint differs from the pin | crate test |
| A4-5 | Machines v0: create → `running` through the driver with the Hetzner mock; quota use counts machines; batches (an `all_or_nothing` batch fails as a whole); stop/start; `:hibernate` and archive `:destroy` refused by the default export gate; `destroy_now` refused for a machine that ran; `destroy_now` of an eval runner deletes it, confirms absence and writes the audit row; a job interrupted before `create` fails with `enrollment_token_lost` on the next boot | e2e |
| A4-6 | The conformance suite against the real service: core all green, the four lifecycle cases of decision 26 green, skips ⊆ the four named | `e2e::platform::the_real_service_passes_the_conformance_suite` |
| A4-7 | The static policy file is reconciled at boot (audited, versioned), a bad file fails the boot, and its layers answer `409 config_managed` to the API | e2e |
| A4-8 | `ever-one provision create` provisions a machine against the mock through the platform listener and prints the `MachineView`; `destroy --mode destroy-now` removes it; `verify-target` prints a `VerifyReport` | e2e |
| A4-9 | `deploy/tailscale/policy.hujson` equals the generator's output for `providers.json`; the policy contains PS §6.2's ACLs and tests and one block per tenant | golden test |
| A4-10 | The binary boots with both backends enabled on mock targets and logs `provisioner-hetzner: backend registered implemented=16`, `provisioner-proxmox: backend registered implemented=17`, `ever-one platform: provisioner target backends backends=hetzner [vm], k8s [sandbox], proxmox [vm]` and `provisioner: started (machines v0, spec 015)` | a run of the binary |
| A4-L (live) | machine provisioned → enrolled → smoke eval in < 10 min on either backend, chosen by the tenant policy | a live run against cloud resources, outside this spec; needs spec 016 |

---

## 6. Not in this spec

The machine-job queue, reconciler, hibernate, resume, upgrade, cost accrual and statements (spec 018); identity
issuance, OpenBao roles and keys, the Tailscale key and device lifecycle (spec 018 with spec 016); exports,
verification, hand-over, wipe and retention (spec 019); tenant-owned targets and the policy admin API; the
runtime binary and enrollment (spec 016); the qcow2/OCI/containerDisk formats, promotion and drift (spec 020); the
Kubernetes backend; hosted manifests, dashboards and the ACL CI apply. Nothing here touches a cluster, the fleet,
the GitOps repository or a cloud account.

---

## 7. Constitution check

| Principle | How this spec meets it |
|---|---|
| I. Everything is a plugin | two backend plugins behind the one seam, each with a mock provider (`provisioner-mocks`); no plugin depends on another (the export gate is a contract slot) |
| II. Permissive licences | the new crates are Apache-2.0 and add no third-party crate the workspace does not already use (`reqwest`, `rustls`, `ring`, `axum`, `sha2`); goss (Apache-2.0) and shellcheck run in CI only; Packer is a build tool (§2.10 #1) |
| III. Addresses, not content | the provisioner stores machine ids, labels and provider ids; no customer name, never the enrollment token |
| VI. Spec first | this spec, approved before its build |
| VII. Done = spec + docs + tests | backend tests against mocks, e2e on real Postgres, the conformance suite, the image's goss tests and validate job, docs in the image README |
| VIII. Self-hostable | the same plugins on the operator's own Hetzner project or Proxmox cluster, credentials by name, mocks for local trials |
| XII. Honesty | every step v0 does not run answers `501` naming the work that adds it; the image without a runtime is labelled and unselectable; the AT-10 probe reports "not run" |
