# Spec 018: Provisioner v1 — identity, lifecycle, hibernation, reconciler, cost

**Parents:**
- [`provisioning-spec.md`](../ever-one-platform/specs/provisioning-spec.md) (PS) §2A.3–§2A.4, §3, §5.4, §6.1, §7.0–§7.10,
  §9.2–§9.3, §12 (AT-02, AT-06–AT-08, AT-13, AT-14, AT-19–AT-22);
- [spec 014](../014-ever-one-platform-api/spec.md) (the contract, `platform-fake`, the conformance suite),
  [spec 015](../015-agent-machines-v0/spec.md) (machines v0, the export gate, decisions 17–23) and
  [spec 016](../016-agent-runtime-v0/spec.md) decision 3 (`:issue-identity` is this spec's), [spec 017](../017-inference-gateway-v0/spec.md)
  (the gateway whose hourly rows feed `inference_usd`);
- constitution I (a fake beside every provider), II, VI–VIII, XII.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Identity issuance** `:issue-identity` (CSR signed by the Instance CA, SAN `spiffe://one.ever.co/instance/<id>`, 7 days; the OpenBao role and volume key; a single-use Tailscale key), `:renew-identity`, `:rotate-identity`, `:revoke` | `provisioner::identity` |
| **Seams with fakes**: `Tailnet` (Tailscale API v2 with an OAuth client; `memory`) and `Bao` (OpenBao cert-auth roles, policies, KV; `memory`) | `provisioner::{tailnet_api, bao}` |
| **`machine.ready`** (identity issued and the tailnet device online with its tags), batch readiness events | `provisioner::identity`, `jobs` |
| **Hibernate** (export gate first; detach and keep the volume, delete the server, the tailnet device and the certificate; audit) and **resume** (stopped → start; hibernated → a new machine on the same target with the kept volume) | `provisioner::{machines_api, jobs}` |
| **Hibernate after 72 h** stopped (automatic when the gate names a verified export, else `machine.hibernate_due` once) | `provisioner::reconcile` |
| **The reconciler** (`fleet.reconcile`, every 5 min): orphans, missing and powered-off machines, label and image drift, the ready watcher; runs and findings recorded | `provisioner::reconcile` |
| **Recovery adopts a created server** (a crash between the backend's `create` and the database update) | `provisioner::jobs` |
| **Cost accrual** `machine_cost_hours`, **`GET /v1/cost-report`**, **`GET /v1/tenants/{t}/cost-statements`** (signed; `inference_usd` from the gateway through the `InferenceCosts` slot) | `provisioner::cost`, `provisioner-api::inference_costs`, `inference-gateway` |

---

## 2. Decisions

### 2.1 Identity (PS §5.4, §7.3 P3/P6/P7; IA §3.3–§3.5)

1. **`:issue-identity` runs in the request** (Ever Ops' enroll handler waits for it), with no transaction held across
   a network call: read the machine, check, call OpenBao and Tailscale, then one short transaction records the
   serial and flips `identity_issued`. **Checks** (each a `409 conflict` with a `reason` Ever Ops maps to
   `enrollment_refused`): the machine is `running` (`state`), `provider_server_id` matches (`binding_mismatch`), on
   Hetzner the `source_ip` matches the primary IPv4 when both are known (`binding_mismatch`), `image_version` matches
   the machine's (`image_mismatch`), and no identity was issued yet unless `reenroll` (`already_issued`).
2. **The certificate**: the CSR's public key is kept; everything else is ours — CN `ins_<id>`, the one URI SAN
   `spiffe://one.ever.co/instance/<instance_id>`, client-auth EKU, `not_after` = 7 days, signed by the
   Instance CA from `instance_ca.{cert_file, key_file}`. Serials are recorded in `identity_certs`; renewal and
   revocation mark them. No CRL in v1: certificates live 7 days and the gateway token is revoked separately (spec 017).
3. **Secrets never stored, never replayed.** The response carries a Tailscale auth key: `:issue-identity` is not
   stored by the idempotency table (its answer holds a secret). A retry with **the same `Idempotency-Key`** re-issues
   (new certificate and key) while the device has not joined; another key gets `409 already_issued`.
4. **OpenBao** (`Bao` seam): the cert-auth role `instance-<id>` (the Instance CA, `allowed_uri_sans` the instance's
   SPIFFE id, policy `instance-<id>` reading `kv-instances/data/<id>/*`), and the volume key
   `kv-instances/<id>/volume` (32 random bytes, written once). `token_bound_cidrs` is set to the tailnet IP once the
   device is seen. The volume key is kept on hibernate (the resume needs it) and on `:revoke`, for spec 019's export
   and wipe; the role is deleted by both (a resumed or re-enrolled machine gets it again at `:issue-identity`). `openbao` (HTTP, token from `token_env`) or `memory`.
5. **Tailscale** (`Tailnet` seam): a single-use, preauthorised key, 15 minutes, tags `tag:agent-instance` and
   `tag:ai-p-<tenant short10>` (PS §6.1), minted at issue time (P6 merged into P7: holding a key between P4 and P7 buys
   nothing without the device); the device is found by hostname `ag-<short10>`. `tailscale` (API v2, OAuth client
   credentials from `client_id_env` / `client_secret_env`) or `memory`.
6. **`machine.ready`** once the identity is issued and the device is online with exactly its tags; a watcher polls
   for up to `ready_timeout_s` (300) after issue, the reconciler re-checks. `machine.ready` is the `batch.member_ready`
   point; `batch.ready` / `batch.partial` / `batch.failed` follow PS §7.10. "bao-edge saw the role log in" (PS §2A.4)
   needs OpenBao's audit stream, which is later work.
7. **`:renew-identity`** needs a live serial of the machine (and the nonce after `:rotate-identity`); **`:rotate-identity`**
   answers a one-shot nonce (stored hashed); **`:revoke`** marks every serial revoked, deletes the role and the device,
   isolates the network (`DenyAll`) and moves the machine to `quarantined`.

### 2.2 Lifecycle (PS §7.4–§7.5, §7.8)

8. **Pause = `:stop`, resume = `:start`** (machines v0). **`:hibernate`** (VM backends) asks the export gate first
   (decision 22 of spec 015: `423 protected {export_not_verified}` until spec 019 registers the real gate), then a
   `machine.hibernate` job: detach the data volume and keep it, `destroy(Machine, reason: hibernate, export_ref)`,
   delete the tailnet device, revoke the serials, write the destroy audit row, state `hibernated`,
   `machine.hibernated {volume_id, export_id}`.
9. **`:resume`**: `stopped` → `:start`; `hibernated` → needs a fresh enrollment token; one transaction moves the
   old row to `deleted` and admits a **new machine** (new `machine_id`, same instance, the same target: sticky, PS §2C
   step 6, quota re-checked) whose provision job attaches the kept volume instead of creating one and records
   `predecessor_machine_id`; `202 {machine_id: <old>, new_machine_id, pjob_id}`; `machine.resumed` on the new machine
   once it runs. The new machine enrolls with `reenroll = true`.
10. **Destroy stays behind the gate** (spec 019): no change to the rules of spec 015 decision 20 / 22.
11. **Hibernate after 72 h** (`hibernate_after_h`, default 72; PS §7.1): the reconciler asks the gate for the
    instance's newest verified export (`export_id: None`); verified → it runs the hibernate itself (subject
    `system:hibernate-after-72h`); refused → `machine.hibernate_due {stopped_since}` once, so the caller runs H0 and
    calls `:hibernate`. Nothing is destroyed without the export.
12. **One lifecycle job per machine** stays (spec 015's `job_running` conflict); the tenant row lock serialises
    admission.

### 2.3 Recovery and the reconciler (PS §7.9; AT-14)

13. **A crash between `create` and the database** (PS §3.3): recovery now looks the machine up by its labels before
    failing a provision job; a server that exists is adopted (provider id, location, IPv4 recorded, the job waits for
    `running`), because the token is already rendered into its user-data. Only when nothing exists does the job fail
    `enrollment_token_lost`.
14. **`fleet.reconcile`** every `reconcile_interval_s` (300), per platform target with a registered backend, under an
    advisory lock (one replica at a time): `find_by_labels` of everything `managed-by` this provisioner, compared with
    the target's rows:
    - a resource with no row (or a `deleted` one), older than `orphan_grace_s` (1800) → finding `orphan` (never
      deleted; staff alert, PS §7.9);
    - a `running` / `stopped` row with no server → `failed`, `machine.unhealthy {provider_missing}`, `machine.failed`.
      The listing is read before the rows, so a provision that ends in between has a server the listing never saw:
      the server counts as gone only when the provider answers `Missing` (its 404) for it; no answer waits for the
      next run;
    - a `running` row whose server is off → one start, `machine.unhealthy {provider_off}`; still off next run → `failed`;
    - labels differing from the row's tenancy → finding `label_drift` (never relabelled); image → `machine.image_drift`;
    - identity issued, not ready, device online → `machine.ready` (the watcher's fallback).
    Every run writes `reconcile_runs` (counts) and `reconcile_findings`; `ever-one provision reconcile` prints the last
    run (operator CLI).

### 2.4 Cost (PS §9.3)

15. **Accrual** (`cost_accrue_interval_s`, 300): each non-deleted machine adds the time since its last accrual to the
    current hour's `machine_cost_hours` row by state, with the target's cost model: `rate_card` (vCPU-hour, GB-RAM-hour
    and disk and IPv4 per month ÷ 730), `provider_pricing` (the backend's `price()`), `tenant_paid` (0). Running and
    stopped machines bear compute (Hetzner bills stopped servers, PS A5); hibernated ones only the volume.
16. **`GET /v1/cost-report`** (`from`, `to`, `period`, `group_by` instance | tenant | client | group | target | backend |
    mode | `label:<key>`, `tenant_id`, `format=json|csv`) and **`GET /v1/tenants/{t}/cost-statements?period=`** (rows
    per instance, totals by kind, client, group, mode, target; `status` closed from the 3rd day of the next month;
    Ed25519 over the canonical JSON with `ONE_PROVISIONER_STATEMENT_KEY` or an ephemeral development key).
    `fx_eur_usd` comes from the configuration (the ECB import is later work); without it the cost routes answer
    `501`. Invoice reconciliation, adjustments and `cost.statement_closed` push are later work.
17. **`inference_usd`** comes from the gateway in-process through the new `InferenceCosts` slot
    (`provisioner-api`): the gateway registers a reader of its hourly rows; plugins never read each other's tables
    (spec 010). Without the gateway, `inference_usd` is 0.

### 2.5 Contract and conformance

18. No breaking change to Provisioner API v1. The conformance case `lifecycle.machine_create_run_destroy` is split:
    the machine's life up to the refused archive destroy stays in it (now **passing** on the real service), and the
    export and archive destroy move to `lifecycle.export_then_destroy` (spec 019). `lifecycle.cost_report_and_statement`
    **passes**. The real service's skips become `tenant_owned_target` (tenant-owned targets), `inference_capture` (the
    inference gateway v1) and `export_then_destroy` (spec 019).

### 2.6 Not in v1 (named)

19. `:upgrade-image` / `:cutover`, `:resize`, `:snapshot`, `:quarantine` (except through `:revoke`), `PUT …/egress`,
    `:rejoin` on Hetzner (Tailscale SSH delivery), event push to the caller's endpoint (pull with long poll stays the
    contract's recovery path), the runtime's `unlock` subcommand (a spec 016 follow-up with the volume key this spec
    writes), exports / wipe / legal hold (spec 019), tenant-owned targets, Kubernetes, alerts and metrics.

### 2.7 Further rules

20. **Proxmox hibernation is a stop.** The Proxmox backend destroys a VM with `destroy-unreferenced-disks=1`, so a
    data disk cannot outlive its VM; on Proxmox (as on Kubernetes, PS §3.8) `:hibernate` stops the VM, keeps it,
    needs no export, and `:resume` starts the same machine. Hetzner keeps decision 8 (server deleted, volume kept).
21. **The identity verbs bypass the idempotency table** (`:issue-identity`, `:renew-identity`, `:rotate-identity`,
    `:revoke`): their answers hold a secret or a certificate. `:revoke` records a finished `machine.revoke` job and
    answers `202 JobAccepted`.
22. **One installation, its own targets.** Job recovery, the reconciler and cost accrual act only on rows of the
    installation's configured targets (two installations, or two test apps, may share a database). Targets that
    share a provider account: a resource belongs to the target its `one.ever.co/target` label names; one without a
    target label is reported once per run. Only machines and their volumes are reconciled (images, firewalls and
    placement groups are shared). A resource becomes an orphan once it stayed unowned for `orphan_grace_s` (its first
    sighting is recorded), because providers do not report creation times uniformly.
23. **`machine.ready` is not in the API-only conformance suite** (a device must join the tailnet, which no caller can
    cause); the implementations' own end-to-end tests assert it. Timers start one interval after boot
    (`reconcile_interval_s`, `cost_accrue_interval_s`; job recovery every `recover_interval_s`, default 60 s).
24. **Image drift** is not checked in v1 (the backends report the image id, the row records the version): spec 020.
25. **An instance id is one caller's for good**: the tailnet hostname, the OpenBao role and the
    SPIFFE id derive from it, so `POST /v1/machines` answers `409 {reason: instance_taken}` when another caller ever
    used it (checked under the admission lock; the other caller's machine id is not revealed). The identity cleanup
    deletes the device recorded at `machine.ready` and any device under the hostname; `machine.ready` never binds a
    device another live machine recorded.
26. **A failed resume goes back to `hibernated`** (Hetzner): compensation removes only what carries the new
    machine's label, the predecessor's volume stays, `machine.failed {resumable: true}` is sent and `:resume` may
    run again. A resumed machine is never "never ran": `destroy_now` with `provision_failed` is refused for it, and a
    destroy takes the kept volume only behind a verified export (or for an eval runner).
27. **No races**: `:renew-identity` needs a running machine and checks the serial and the rotation nonce under the
    machine row's lock, and the presented certificate is superseded (it cannot renew twice); a same-key
    `:issue-identity` retry stops once the device joined; `:issue-identity` is refused while a lifecycle job other than
    the provisioning runs (`job_running`); `:revoke` quarantines first, answers `503` when the device or role cannot be
    deleted (a retry finishes it) and records its job as finished; the hibernate job re-checks the state, records
    `stopped` after the power-off, deletes the device and role before anything else and stops if the volume cannot be
    found; the reconciler fails or restarts a machine, and starts a 72 h hibernation, only under the tenant lock with
    the state unchanged and no job running (Kubernetes machines are off the 72 h timer); accrual is compare-and-set on
    `accrued_until`; an existing volume key is recognised by OpenBao's check-and-set refusal only; a cost statement
    outside `dev` needs `ONE_PROVISIONER_STATEMENT_KEY` (`501` otherwise), and `verify` checks integrity under the
    declared key (a caller pins `key_id`). Inference without machine time in a period still gets its row (`cost_basis:
    inference_only`), so a statement's total is every instance's machine and inference cost; `InferenceCosts` reads
    hours (`usd_by_hour`).

### 2.10 Settled choices

1. The Tailscale key (PS §7.3 P6) is minted in P7, at issue time.
2. `machine.ready` without the bao-edge login check (it needs OpenBao's audit stream).
3. No CRL; 7-day certificates.
4. Hibernate after 72 h for every stopped machine (the 24 h `suspended` rule is the caller's to apply by calling
   `:hibernate` earlier).
5. Stopped machines bear compute cost.
6. `fx_eur_usd` from configuration until the ECB import.
7. `:issue-identity` re-issues on a same-key retry instead of replaying a stored secret.
8. Proxmox hibernation is a stop (decision 20).

---

## 3. Plugin and crate surface

- `provisioner`: modules `identity`, `bao`, `tailnet_api`, `reconcile`, `cost`; migration
  `20261025300000_provisioner_v1.sql` (`identity_certs`, `reconcile_runs`, `reconcile_findings`,
  `machine_cost_hours`, machine columns for the tailnet device, identity, readiness, predecessor and accrual); config
  `instance_ca`, `bao`, `tailnet`, `endpoints`, `hibernate_after_h`, `reconcile_interval_s`, `orphan_grace_s`,
  `ready_timeout_s`, `cost_accrue_interval_s`, `fx_eur_usd`, `statement_key_env`.
- `provisioner-api`: `InferenceCosts` + the `InferenceCostSources` slot; `inference-gateway` registers into it.
- `server`: the slot in the composition root; `ever-one provision reconcile`.
- `platform-conformance`: the split case; `platform-fake` keeps passing every case.

## 4. Acceptance criteria

| # | Criterion | Proof |
|---|---|---|
| A1-1 | `:issue-identity` signs only for the bound machine: each binding check has a known-bad control; the certificate has the one SPIFFE SAN, ≤ 7 days, chains to the Instance CA; the role and volume key exist; the Tailscale key is single-use with the two tags; nothing secret is stored | e2e + unit |
| A1-2 | `machine.ready` once the device joins; `batch.member_ready` / `batch.ready` | e2e |
| A1-3 | **Ever Ops creates, pauses, resumes and destroys only through the API** on the Hetzner and Proxmox doubles: create → identity → ready → `:stop` → `:start` → `:hibernate` (refused without a verified export; with a fixture gate standing in for spec 019's gate: volume kept, server gone, audit row) → `:resume` (new machine, kept volume, same target) → `:destroy {archive}` (refused without the gate; with it: everything gone, audit row) | e2e |
| A1-4 | **Chaos, then no orphans**: a crash between `create` and the database is adopted on recovery; an out-of-band delete → `failed` + `provider_missing`, while a server only the listing missed leaves its machine `running`; an out-of-band power-off → restarted once; a stray managed resource is reported `orphan` (the known-bad control); the run after the chaos reports **no orphan** over the fleet | e2e |
| A1-5 | Hibernate after 72 h: with the gate verifying, a machine stopped past the limit is hibernated; without, `machine.hibernate_due` once | e2e |
| A1-6 | Cost: accrual by state and cost model; the cost report's `group_by=tenant` sums equal the per-instance rows and the statement totals; `total_usd = machine_usd + inference_usd` with the gateway's cost; the statement verifies | e2e + unit |
| A1-7 | Conformance: the real service passes `machine_create_run_destroy` and `cost_report_and_statement`; skips are `tenant_owned_target`, `inference_capture`, `export_then_destroy` | e2e |
| A1-8 | The OpenBao and Tailscale clients send the documented requests (doubles) | unit |

## 6. Constitution check

I (every new seam has a fake: `memory` Tailnet and Bao, the doubles), II (plugins stay siblings: the inference cost
crosses through a contract slot), VI (this spec), VII–VIII (a known-bad control per check), XII (no secret stored or
logged: the Tailscale key and the volume key never touch Ever One's database).
