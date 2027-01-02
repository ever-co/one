# Agent runtime (instance agent) — Ever One plugin `agent-runtime`, binary `ever-instance-agent`: build specification

> **Key decisions.**
> The agent runtime is a **Ever One plugin**: `crates/plugins/agent-runtime` in **`ever-co/one`**
> (Apache-2.0), built under Ever One's plugin host conventions (`crates/plugin-host`,
> `crates/plugin-api`; the host is specified in the repo's `specs/001-platform`) and **released as
> a signed binary baked into the base image**, self-updated in place; its build, signing keys and rollout
> channel are Ever One's.
> - **All runtimes from day one.** The Claude Code (CLI and Agent SDK), Codex, OpenClaw and
>   OpenHands adapters are supported (§6.4–§6.8; OpenClaw under the constraints of §6.7); a
>   `ever-zero` adapter is reserved (§6.10); the image bakes all of them (provisioning §4.2); the
>   capability matrix is filled for each (§6.9); evals run per runtime (§13).
> - **General Ever One API.** The Runtime API is an Ever One-defined, versioned protocol
>   (`instance-proto` + OpenAPI, §0A) served by the instance's **controller**: Ever Ops for its instances
>   (client #1), later Ever Apps hosting and Ever Zero. **Ever One owns its semantics; Ever Ops implements
>   it** and its API documentation points here. The runtime carries no Ever Ops-specific logic.
> - **Operated and automated agents; gate modes.** An instance runs as a
>   human-operated agent (`managed = true`) or an automated one (`managed = false`: no operator session
>   expected). The engagement's `gate_mode` — `buyer_approves` (default), `provider_decides` or
>   `no_gate` — decides what the runtime gates on an automated instance and whom the approval request
>   names (the buyer; `no_gate` only logs); operated instances keep the operator gate in every mode.
>   Production deploys run only in environments the client enabled (`production_deploy_approved`,
>   `deploy_envs`) and need the client's explicit approval of each one, except an **automated agent under
>   `no_gate` with a standing deploy consent for that environment** (`deploy_consents`); `pr.merge`
>   always needs the client's approval of each merge (§7.4). Idle and stuck detection and the inference
>   budgets apply unchanged.
> - **Retention and destroy.** The retention job uses the engagement's
>   `retention_days` (7–180, default 30); an agent machine is destroyed only after a verified workspace
>   export kept for that period, with an audit record (§8; provisioning §7.8).
> - **Buyer-facing text names the platform "via Ever" only** (§6.6).
> - **Self-hosting.** The same binary runs against a self-hosted Ever One; the secrets edge is
>   OpenBao's `bao-edge` or Ever One's built-in secrets backend serving the same paths (provisioning
>   §2D), so nothing changes on the machine.
> - **This spec and provisioning agree:** SPIFFE-style URI SAN, 7-day certificates renewed at ⅔
>   (§3.2–§3.4); `enroll.toml`, `/srv/workspace`, `/opt/ever-instance-agent` and the rest of provisioning
>   §8.1's layout (§2.3, §11.4); the unprivileged supervisor, with root only in oneshot units (§2.1,
>   §2.4); `/metrics` scraped over the tailnet (§10.1, §11.1); an encrypted data export, never a VM
>   snapshot (§8); provisioning steps P10–P12 are Ever Ops' (PS §7.3); the inference gateway mints the
>   inference token (§4.2).
>
> **The two sides.** The runtime runs on every agent machine
> and talks to **two** sides: the **controller** (Ever Ops, `ever-co/ops`, `ops-app.ever.co`), which hosts
> the **Runtime API** it speaks — enroll, link/task stream, heartbeat and health, meter events, diary
> records, secret lease, cert-renew relay, uploads and the operator session broker — and **Ever One**,
> which provides the machine (image, Tailscale, firewall, LUKS volume), the secrets edge (`bao-edge`), the
> inference gateway and log shipping (§0A). In this spec, "the platform" means **Ever Ops** where it
> refers to the control plane (customers, engagements, tasks, approvals, diary, metering, budget policy,
> operators) and **Ever One** where it refers to machines, images, identity material, secrets transport
> or inference. "Client" means an Ever Ops **customer**; a provider is an agency on Ever Ops (an Ever One
> tenant), not the platform. Wire- and host-level names (`ever-instance-agent`, the `ever-agent` and
> `ever-ops` users, the `ever` MCP server, `X-Ever-*` headers, `ever-tech.meter.v1`) are contract names,
> as PS lists them.

*This is the build-level spec for the Rust binary that runs on every agent VM. The agent repository
format (the release bundle, `agent.lock.json`, the action vocabulary, `tools/mcp.toml` and evals) is the
controller's (Ever Ops'). Machines, images and network are in
[`provisioning-spec.md`](provisioning-spec.md) (PS); the model path is
[`inference-gateway-spec.md`](inference-gateway-spec.md) (IG); the contract is
[`../README.md`](../README.md) §2, which also defines the shorthands PS, IA and IG. Its settled
choices are **Q-NEW-I<n>** in §15.*

## 0. Premises (read first)

| # | Premise | Source / reason |
|---|---|---|
| B1 | The binary is `ever-instance-agent`, built from the Ever One plugin `crates/plugins/agent-runtime` in the **`ever-co/one`** Cargo workspace (the plugin also registers the runtime's release channel, `GET /v1/runtime-releases`, with the plugin host). Wire types of the Runtime API live in `crates/contracts/instance-proto` (contracts tier, no I/O), published from `ever-co/one` as a versioned crate that every controller depends on (`ever-co/ops` first), so the sides cannot drift. **`instance-proto` owns the semantics of every `/v1/instance/*` route and link frame**; a controller implements them and may not add or change a field. | Ever One workspace (`crates/contracts`, `crates/plugins`); shared workspace lints |
| B2 | The stack is Rust 2024 with `tokio`, `rustls` (OpenSSL is banned, as in `deny.toml`), `reqwest` + `tokio-tungstenite` for HTTP and WebSocket, `sqlx` with the SQLite feature for the local outbox, `tracing` (JSON output), `rcgen` for CSRs, `minijinja` for prompt rendering, `nix` for peer credentials and `zbus` to start and stop the `ever-harness@` systemd units. The workspace lints apply: `unsafe_code = forbid`, `unwrap_used = deny`, no unbounded channels. | the shared Rust stack |
| B3 | Machines reach the controller and Ever One over **Tailscale only** (the installation's tailnet, PS A9). The one exception is the enrollment call: it runs before the machine has joined the tailnet, so it goes to the controller's public enrollment URL (`platform_url`; Ever Ops: `https://ops-instance.ever.co/v1/instance/enroll`, PS A8; the host is the controller's choice). MagicDNS names below (`instance-api`, `gateway-link`, `llm`, `bao-edge`, `<tailnet>.ts.net`) are placeholders. See Q-NEW-I5. | enrollment runs before the tailnet join |
| B4 | The gateway link is a mTLS **WebSocket** to Ever Ops' Instance API (the Runtime API), backed by Valkey streams on the controller's side. A VM must never reach Valkey directly, so the Instance API fronts it. The `InstanceLink` trait (§7.1) admits another transport, such as an Ever Works Fleet link. | the controller's design |
| B5 | The base image `ever-agent-base-YYYY.MM` pins the runtime CLIs (Claude Code, the Claude Agent SDK bridge, Codex CLI, OpenClaw, the OpenHands agent-server image digest — all enabled; an Ever Zero slot reserved), Node 26, Rust, Git ≥ 2.41, `gh`, `tmux`, `mise`, rootless Docker, `chrony`, `nftables`, Tailscale, Vector and node-exporter, in every target format (Hetzner snapshot, Proxmox template, qcow2, KubeVirt containerDisk for Kubernetes `vm` mode, OCI image for the default gVisor `sandbox` pods; PS §4.1). | PS §4 |
| B6 | Runtime CLI flags named here (`claude -p --output-format stream-json`, `codex exec --json`, OpenClaw Gateway methods, the OpenHands agent-server REST API) match the versions pinned in the image. Each adapter keeps a **compat table** keyed by runtime version, and it refuses to start on a version that is not in its table. | flags change between releases |
| B7 | Billing rounds to 6-minute increments. Ever Ops' metering **worker** does the rounding, not the instance agent. The instance agent reports exact transitions. | Ever Ops' metering |
| B8 | **Sibling specs win in their own areas, and this spec conforms to them.** [`provisioning-spec.md`](provisioning-spec.md) (Ever One) owns the image, users and uids, systemd units, cloud-init, the enrollment exchange and identity issuance, Tailscale tags, egress layers, disk layout and the LUKS data volume (its §1, §2A, §4.4, §5, §6, §8). [`inference-gateway-spec.md`](inference-gateway-spec.md) (Ever One) owns the gateway token, budgets enforcement and model routing. **This spec (with `instance-proto`) owns the Runtime API contract** — the routes and frames of §0A, the enrollment request, response and errors of §3.3, the frame catalogue of §7.1 and the meter-event wire type of §9.1; Ever Ops' API implements it and only points here. Ever Ops' metering and billing owns meter ingestion, validation and the fold and agrees the event fields with §9.1; Ever Ops' connector gateway owns what happens behind `/v1/instance/github/token` and the action paths. This spec also owns the binary's internals: actors, adapters, the task loop, policy enforcement on the VM, the relay and broker, the diary builder and sessions. Where other text differs from those specs in their own areas, they win. | coherence of the spec set |
| B9 | **One binary for every caller, tenant and target.** The runtime holds no tenant-specific code or keys; a provider's agent reaches the machine only as the release bundle the controller delivers, its tool secrets only through the controller's secret lease, and its tenancy only as labels (PS §2B). The machine never knows the customer's or the provider's name. It runs the same on every target backend (PS §3.5–§3.8); only the gVisor `sandbox` pods on Kubernetes (the default there) use the substitutions of PS §3.8 and the sandbox profile of §11.7 (`run --init`, one uid, userspace tailscaled, a CSI-encrypted volume). | README §3 |
| B10 | **Operated or automated** and **gate mode**: `managed` (`true` = operated) and the engagement's `gate_mode` with its `[gate]` settings come from the controller (signed enrollment response, `config.update`); they change who approves and which gated kinds wait for approval, never egress, git policy, forbidden kinds, environment scrubbing or recording (§7.4). | the controller's team and security model |
| B11 | **Self-hosted Ever One**: the runtime cannot tell; endpoints, trust anchors and the secrets edge come from the enrollment response and the image (PS §2D). | README §1 |

## 0A. The contract: what the runtime speaks, and what Ever One provides

The runtime is shipped by Ever One. The Runtime API it speaks is a **Ever One-defined, versioned
protocol** (`instance-proto` types + an OpenAPI document) served by the instance's
**controller**: Ever Ops for every Ever Ops instance ([`../README.md`](../README.md) §2, "Runtime API");
later controllers (Ever Apps hosting, Ever Zero agents) serve the same routes. Everything the runtime
calls is listed here; anything else is blocked by egress (§11.2).

**Contract ownership.** Ever One's `instance-proto` (B1) and this section own the
semantics of `/v1/instance/*`: **one mTLS WebSocket `/v1/instance/link` with the frame catalogue of
§7.1**, plus the HTTP routes `/meter-events`, `/uploads`, `/github/token`, `/cert/renew`,
`/secrets/lease` and the public `/enroll` (§3.3). **Ever Ops implements them**; its
API documentation points here and adds nothing to the wire. The other two
contracts are the Provisioner API (PS §2A.3) and the Inference API (IG §3.2); PS §2A has the ownership
table.

### 0A.1 Runtime API (defined by Ever One, served by the controller — Ever Ops —, called by the runtime)

Transport: HTTPS + WebSocket over the tailnet to `tag:runtime-api` (enrollment excepted: public HTTPS to
`https://ops-instance.ever.co` for Ever Ops), mTLS with the instance certificate (issued by Ever One's
Instance CA, URI SAN `spiffe://one.ever.co/instance/<id>`, trusted by Ever Ops), API version in the path
(`/v1/instance/*`) and in the link subprotocol (`ever-instance.v1`). Route semantics are Ever One's
contract (`instance-proto`, B1); Ever Ops implements them.

| Capability | Route / frame | This spec | Notes |
|---|---|---|---|
| **Enroll** | `POST https://ops-instance.ever.co/v1/instance/enroll` (public, one call, no client cert; the token is in the body) | §3.1–§3.3 | Ever Ops checks and consumes the token, then gets the identity material from Ever One (`:issue-identity`, PS §5.4) and signs the combined response; errors: `401 enrollment_refused` with a reason code (§3.3) |
| **Cert renew / rotate** | `POST /v1/instance/cert/renew` | §3.4 | Ever Ops authenticates the caller and relays the CSR to Ever One's `:renew-identity` |
| **Task stream** (link) | `wss://…/v1/instance/link` frames `task.assign`, `task.message`, `task.cancel`, `action.result`, `instance.command`, `config.update` down; `task.state`, `task.progress`, `action.request`, `question`, `diary.upsert`, `usage.batch`, `alert`, `session.event` up | §7.1 | Valkey-backed on Ever Ops' side |
| **Heartbeat / health** | `health` frame every 30 s; meter `heartbeat` events every 60 s while `working` | §10.1, §9.2 | Ever Ops derives `instance.unresponsive` / `failed` from silence |
| **Meter** | `POST /v1/instance/meter-events` | §9.1–§9.3 | schema `ever-tech.meter.v1` (Ever Ops' metering) |
| **Diary** | `diary.upsert` frames; screenshot uploads through presigned URLs from `POST /v1/instance/uploads` | §9.4 | diary storage is Ever Ops' |
| **Secret lease** (Ever Ops-owned items only) | `POST /v1/instance/secrets/lease {item: "mcp/<server>"}` → the provider's tool secrets for that MCP server; `POST /v1/instance/github/token` (connector gateway) → repo-scoped installation tokens | §4.2, §5.1 | never written to Ever One's OpenBao; **never carries the inference token**, which the gateway mints into the secrets edge (§4.2 path a, IG §3.1) |
| **Uploads** | `POST /v1/instance/uploads` (transcripts, recordings, screenshots) and the export URLs Ever Ops relays from Ever One (PS §7.6) | §2.5, §9.4, §12 | the VM never holds bucket credentials |
| **Session broker** | `session.event` frames; attach requests arrive as `instance.command` or from Ever Ops' `tag:session-broker` over Tailscale SSH | §12 | operator identity and provider scoping are Ever Ops' |
| **Release fetch** | bundle URL + signature in the enroll response and in `upgrade_release` | §10.2 | Ever Ops' agent registry |

### 0A.2 Ever One services the runtime calls directly

| Service | Endpoint | This spec | What for |
|---|---|---|---|
| **Secrets edge** (`bao-edge` over OpenBao; Ever One's built-in backend on small self-hosts, PS §2D) | `https://bao-edge.<tailnet>.ts.net` (`tag:platform:443`), cert login as `instance-<id>` | §4.2–§4.3 | Ever One-owned lease items: `llm` (gateway token, minted and written by the inference gateway), `relay` (allowed models / budget overrides from the registered policy), `volume` (LUKS key, read by the root `unlock` oneshot; VM guests only — `sandbox` pods use CSI encryption, §11.7), `archive` (age recipient) |
| **Inference gateway** | `https://llm.<tailnet>.ts.net` (`tag:inference-gateway:443`) | §4.4 | every model call, through the local relay; budget `429`s are authoritative |
| **Log shipping** | Loki push on `tag:platform:3100` (Vector) | §2.5 | journald, kernel, metadata events |
| **Metrics** | scraped over the tailnet by Ever One's vmagent (`tag:monitoring` → `:9100`, `:9469`) | §10.1 | nothing scrapes from outside the tailnet; the `co_runtime_*` series are listed in §10.1 (Ever Ops keeps the metric registry) |

### 0A.3 What Ever One provides on the machine

| Item | Provided by | Spec |
|---|---|---|
| Base image `ever-agent-base` (OS, toolchains, pinned runtime CLIs, users, units, hardening, trust anchors) | Ever One image pipeline | PS §4 |
| The runtime binary itself, its signing key (minisign/cosign), release channel and staged rollout plan | Ever One CI (`ever-co/one`, tag `instance-agent-vX.Y.Z`) | §10.3, Q-NEW-I10 |
| Tailscale (pinned `tailscaled`, auth key at enrollment, per-provider tags, ACL) | Ever One tailnet | PS §5.4, §6 |
| Provider firewall, nftables/unbound egress base, base allowlist `egress-base.txt` | Ever One | PS §3.5–§3.6, §6.3 |
| LUKS data volume and its key in `kv-instances/<id>/volume` | Ever One provisioner | PS §8 |
| Instance identity (Instance CA, OpenBao role `instance-<id>`, bao-edge) | Ever One | PS §5.4, §4.3 here |

Ever Ops provides, over the Runtime API, everything engagement- or agent-specific: the release bundle,
the signed egress policy's agent and customer sets, tasks, approvals, tool secrets, GitHub tokens, the
operator sessions and the meter/diary sinks.

### 0A.4 Compatibility

- The runtime supports the current and the previous Runtime API version; `hello` carries
  `agent_version` and the `instance-proto` version, and Ever Ops' `welcome` names the version it will
  speak (Q-NEW-I9).
- A Runtime API change ships in Ever Ops **after** an `instance-proto` release in `ever-co/one` and a
  runtime release that supports it reached 100 % of instances (§10.3).
- Ever One's endpoints (bao-edge, inference gateway) are versioned in their own specs and never
  depend on Ever Ops being up: an Ever Ops outage stops tasks (link lost, §9.3) but not secret renewal or
  the volume unlock.

## 1. Responsibilities and non-goals

**Responsibilities**
1. **Enroll once.** Exchange a one-time token for an instance identity (an mTLS certificate), join
   the tailnet, and keep the identity fresh by rotating it.
2. **Install the pinned agent release.** Fetch the signed bundle, verify it, install the MCP
   servers and toolchains it pins, render the runtime configs, and run the smoke eval.
3. **Lease secrets** from OpenBao (Ever One, through bao-edge) with short-lived tokens, and the
   Ever Ops-owned items through the Runtime API's secret lease, holding only what §4.1 allows.
4. **Broker credentials** without exposing them: run a local model relay (§4.4), a git credential
   helper (§5.1) and a read-only `gh` shim (§5.2).
5. **Run tasks.** Take tasks and events from the gateway link, drive the **runtime adapter**, and
   stream progress, actions and questions back (§6, §7).
6. **Enforce policy on the VM.** Classify every outbound effect against `[policy]` before the
   gateway sees it, block forbidden git operations, and scrub the environment of every child
   process (§5.3, §11.5).
7. **Meter and record.** Emit meter events for every activity transition and a heartbeat every
   60 s while `working`. Build the per-hour **work diary**. Buffer both while offline (§9).
8. **Serve operators.** Provide session attach, recording, take-over and audit events (§12).
9. **Report health**, update itself, and raise alerts (§10).

**Non-goals**
- Holding client chat or tracker tokens, or talking to Slack, Telegram, Discord, Linear, Plane,
  GitHub's write API or e-mail. Ever Ops' connector **gateway** does all of that.
- Deciding prices, payments, rounding or ledgers, or setting budgets. Prices and payments are Ever
  Now's; metering, rounding and provider payouts are Ever Ops' worker's; the inference gateway enforces
  the budgets Ever Ops registers. The runtime never shows a buyer anything about money.
- Approving actions. The approver — the operator on an operated instance, the client owner (or, for
  trusted kinds, the provider's prior marking) on an automated one, per the gate mode — decides in
  Ever Ops; the instance agent only classifies, names the approver and waits (§7.4).
- Scheduling work across instances, or cron heartbeats. The gateway routes tasks to instances.
- Provisioning or destroying its own VM. Ever One's provisioner does that through the provider
  APIs, when Ever Ops asks (PS §2A).
- Running more than one client, or more than one provider's agent. There is one instance per VM, always.

## 2. Process model, config, systemd, logging

### 2.1 Components

There is one supervisor process, `ever-instance-agent run`. It runs as the unprivileged uid
`ever-agent` (990, provisioning §4.4). Harness processes do **not** run as its children: each one
runs in its own systemd unit, `ever-harness@<task_id>.service`, as uid `agent`. The supervisor
starts and stops those units over D-Bus, and a polkit rule limits it to those units only.
Inside the supervisor, tokio tasks act as actors and talk over **bounded** `mpsc` channels:

```
                    ┌───────────────────────────── ever-instance-agent (uid ever-agent) ─────────────────────────────────┐
 Ever Ops      ◄──► │ link        : mTLS WebSocket client, reconnect, frame codec, ack, clock offset (§7.1)              │
 Runtime API        │ supervisor  : owns instance + task state machines, slots, timers, policy, commands (§7, §8)    │
                    │ adapter mgr : one RuntimeAdapter per runtime; starts ever-harness@<task> units (§6)            │
 inference gw  ◄──► │ relay       : LLM forwarder 127.0.0.1:8787; model allowlist, usage capture, budget (§4.4)      │
 bao-edge      ◄──► │ secrets     : OpenBao cert login, lease renewal, in-memory secret store (§4)                    │
                    │ broker      : unix sockets cred.sock / hook.sock / mcp.sock (peer-cred checked) (§5, §6.6)      │
                    │ recorder    : meter events, diary builder, SQLite outbox (§9)                                   │
                    │ sessions    : tmux server for uid agent, attach, asciicast recording (§12)                      │
                    │ health      : probes, /metrics :9469 (tailnet + loopback), alerts, self-update (§10)            │
                    └────────────────────────────────────────────────────────────────────────────────────────────────────┘
   ever-harness@<task_id>.service (uid agent): `ever-instance-agent harness-shim --run <run_id>` → claude / codex /
        openclaw gateway / openhands agent-server; `ever-instance-agent mcp-serve`; git → `… git-credential`; hooks → `… hook <event>`
   ever-egress.service (uid ever-egress): `ever-instance-agent egress` (CONNECT proxy, provisioning §6.3)
```

**The harness shim.** A systemd unit's stdio cannot be piped to another process, so each harness
unit runs `ever-instance-agent harness-shim --run <run_id>`. The shim spawns the runtime, connects
the runtime's stdin and stdout to `/run/ever-instance-agent/runs/<run_id>.sock` (served by the supervisor)
and relays the bytes. If the supervisor restarts, the shim buffers up to 8 MiB and reconnects, so
a supervisor restart or self-update does not kill a running harness. A supervisor that is gone
for more than 5 minutes makes the shim stop the runtime at a turn boundary.

The supervisor is the only writer of state. All other components send it commands and receive
snapshots (`tokio::sync::watch`). Each state change is first written to SQLite (`state.sqlite`,
WAL mode) and only then acted on, so a crash cannot lose a transition.

### 2.2 CLI subcommands

| Subcommand | Runs as | Purpose |
|---|---|---|
| `run --config <path> [--init]` | `ever-agent` (systemd) | the daemon; `--init` only on gVisor pods (PS §3.8, §11.7), where it is the container's entrypoint, enrolls itself, and supervises the harness, MCP and egress processes itself instead of systemd units |
| `enroll [--token <t>]` | root (`ever-agent-enroll.service`, oneshot); on `sandbox` pods run in-process by `run --init` as `ever-agent` (§11.7) | first enrollment, which reads `/etc/ever-instance-agent/enroll.toml` (provisioning §5), a manual re-enroll by an operator, or a `:rejoin` token (§3.3). Writes the identity into `/run/ever-instance-agent/tls/` as `ever-agent`, then deletes `enroll.toml` |
| `unlock` | root (`ever-srv-unlock.service`, oneshot) | logs in to the secrets edge with the instance certificate, reads `kv-instances/<id>/volume`, opens the LUKS mapping of the data volume (first boot: `luksFormat` + `mkfs.ext4`), zeroizes the key; `srv.mount` and the bind-mount units then mount it (provisioning §8.1–§8.2). The supervisor never holds the volume key |
| `egress` | `ever-egress` (`ever-egress.service`) | HTTP CONNECT proxy on `127.0.0.1:3128` with the signed host/SNI allowlist (provisioning §6.3) |
| `harness-shim --run <run_id>` | `agent` (`ever-harness@<task_id>.service`) | spawns the runtime and relays its stdio to the supervisor (§2.1) |
| `status [--json]` | `ever-agent` / `ever-ops` | identity, state, release, link, outbox depth (secrets are never printed) |
| `doctor [--json]` | `ever-agent` / `ever-ops` | read-only checks: versions vs compat tables, disk, clock, egress, cert expiry, Docker, runtime health |
| `git-credential <get\|store\|erase>` | uid agent (called by git) | credential helper → `cred.sock` (§5.1) |
| `gh-exec -- <args>` | uid agent | read-only `gh` shim (§5.2) |
| `git-pre-push <remote> <url>` | uid agent (git hook) | branch-push policy (§5.3) |
| `hook <event>` | uid agent (Claude Code hooks) | forwards hook JSON to `hook.sock` and prints the decision (§6.4) |
| `mcp-serve --run <run_id>` | uid agent | stdio MCP server `ever` → `mcp.sock` (§6.6) |
| `watch <run_id>` | uid agent / operator | renders a run's event stream in a terminal (§12) |
| `attach <run_id> [--drive\|--takeover]` | `ever-ops` | tmux attach helper (§12) |
| `self-test` / `selftest` | `ever-agent`; also as the image test (provisioning §4.5) | checks run by a new binary before cut-over (§10.3) |
| `rollback` | root (`ever-instance-agent-rollback.service`, oneshot) | points `current` back at the previous binary (§10.3) |

### 2.3 Config file `/etc/ever-instance-agent/config.toml`

Before enrollment, the only file is `/etc/ever-instance-agent/enroll.toml` (TOML).
cloud-init, the Proxmox guest agent or a Kubernetes Secret writes it (owner root, mode 0600); its exact
content is provisioning §5.1: `platform_url`, `instance_id`, `token` (an `etie_…` one-time token with a
15-minute TTL) and `mode`. Everything else the binary needs it reads locally (`image-version` from
`/etc/ever-instance-agent/image-version`; the provider server id from the backend's metadata service,
the Proxmox SMBIOS serial or the KubeVirt firmware serial) or receives in the enrollment response
(`machine_id`, region, env). The file is deleted after a successful enroll.

The enroll step renders `config.toml` from the enrollment response (owner `ever-agent`, mode 0640). The
`mode` in `enroll.toml` is only a hint: the controller's enrollment response is authoritative, and it
also carries `managed`, `gate_mode` and the `[gate]` table (§3.3, §7.4).

```toml
schema_version = 1
instance_id = "0192f4a0-7c3e-7d2a-9b1e-3c5d8e2f4a61"
machine_id = "mch_01jbx7k3a1b2c3d4e5f6g7h8j9"
mode = "production"                       # production | trial | eval
managed = true                            # true = operated (a human operator), false = automated agent (§7.4)
gate_mode = "buyer_approves"              # buyer_approves | provider_decides | no_gate (§7.4); the engagement's choice
retention_days = 30                       # the engagement's export retention (7–180); informational on the machine
platform_url = "https://ops-instance.ever.co"       # the controller's Runtime API (Ever Ops), public enroll only (key name kept)

[gate]                                    # signed by the controller; changed only through config.update (§7.4)
trusted_action_kinds = []                 # provider_decides only: gated kinds the provider marked trusted; never deploy.production, deploy.preview or pr.merge
production_deploy_approved = false        # the client owner enabled agent deploys to production for this engagement
deploy_envs = []                          # environments the client owner enabled for agent deploys (preview and production); empty = none
deploy_consents = []                      # automated + no_gate only: standing per-environment deploy consents, e.g. [{ env = "prod", consent_ref = "dcn_…" }]
waiver_ref = ""                           # the engagement's waiver acceptance (provider_decides / no_gate); audit tag only

[endpoints]                               # tailnet_endpoints from the enrollment response (provisioning §5.4)
link_url = "wss://gateway-link.<tailnet>.ts.net/v1/instance/link"   # controller (Ever Ops, tag:runtime-api)
api_url  = "https://instance-api.<tailnet>.ts.net"                  # controller (Ever Ops, tag:runtime-api)
llm_url  = "https://llm.<tailnet>.ts.net"                          # Ever One inference gateway
bao_url  = "https://bao-edge.<tailnet>.ts.net"                      # Ever One secrets edge

[identity]
dir = "/run/ever-instance-agent/tls"      # key.pem (tmpfs, provisioning §8.1), cert.pem, ca.pem
renew_at_fraction = 0.667                 # renew at ⅔ of the 7-day lifetime

[paths]                                   # provisioning §8.1 is the authority
state_db    = "/srv/state/ia/state.sqlite"               # on the LUKS data volume
releases    = "/srv/agent/releases"                      # <slug>@<version>/, last 2 kept
rendered    = "/srv/agent/runtime"                       # rendered per-runtime configs (owner ever-agent, read-only to agent)
workspace   = "/srv/workspace"                           # mirrors of client repos
tasks       = "/srv/work"                                # per-task worktrees
memory      = "/srv/memory"                              # client memory repo checkout (read-only to agent, §6.6)
home        = "/home/agent"                              # $HOME of agent, bind-mounted from /srv/state/home-agent
run_dir     = "/run/ever-instance-agent"
transcripts = "/var/lib/ever-instance-agent/transcripts" # bind mount of /srv/state/ia-transcripts
recordings  = "/var/lib/ever-instance-agent/recordings"  # bind mount of /srv/state/ia-recordings
diary_spool = "/srv/state/ia-diary"

[metrics]
listen = ["<tailnet IP>:9469", "127.0.0.1:9469"]  # scraped by tag:monitoring over the tailnet

[link]
health_interval_secs = 30
reconnect_backoff_max_secs = 60
offline_pause_after_minutes = 30

[meter]
heartbeat_secs = 60
outbox_max_events = 100000
outbox_max_age_days = 7

[relay]                                        # the "LLM forwarder" of provisioning §4.4
listen = ["127.0.0.1:8787"]
rootless_docker_host_loopback = true           # sandbox containers reach it through rootless Docker's host-loopback address (§11.2)

[adapters]
enabled = ["claude-code", "codex", "openclaw", "openhands"]   # all from day one; the release's [runtime] picks one; "ever-zero" reserved (§6.10)

[adapters.claude-code]
driver = "cli"                                 # cli | sdk (Q-NEW-I3)

[sessions]
tmux_socket = "/run/ever-instance-agent/tmux/agent.sock"
record = true

[update]
pin = "0.3.1"                                  # set by the controller within Ever One's rollout stage (§10.3); never "latest"

[log]
level = "info"
format = "json"
```

A malformed value **fails the boot** with exit code 78 (`EX_CONFIG`). systemd does not restart on 78
(§2.4), and Ever Ops marks the instance `failed` once health stays silent (§8).

### 2.4 systemd units

`/etc/systemd/system/ever-instance-agent.service` (the supervisor; unprivileged):

```ini
[Unit]
Description=Ever agent runtime (instance agent)
After=network-online.target tailscaled.service chrony.service ever-agent-enroll.service ever-srv-unlock.service srv.mount
Requires=srv.mount
RequiresMountsFor=/srv
After=apparmor.service
Wants=network-online.target
StartLimitIntervalSec=600
StartLimitBurst=5
OnFailure=ever-instance-agent-rollback.service

[Service]
Type=notify
NotifyAccess=main
WatchdogSec=60
ExecStart=/usr/local/bin/ever-instance-agent run --config /etc/ever-instance-agent/config.toml
Restart=always
RestartSec=5
RestartPreventExitStatus=78
TimeoutStopSec=150
KillMode=mixed
User=ever-agent
Group=ever-agent
SupplementaryGroups=agentsock
CapabilityBoundingSet=
AmbientCapabilities=
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=/run/ever-instance-agent /srv/state/ia /srv/state/ia-diary /srv/memory /srv/agent /opt/ever-mcp /opt/ever-instance-agent /var/lib/ever-instance-agent
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectClock=yes
ProtectControlGroups=yes
RestrictSUIDSGID=yes
RestrictNamespaces=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service
RuntimeDirectory=ever-instance-agent
RuntimeDirectoryMode=0751
RuntimeDirectoryPreserve=yes
LimitNOFILE=65536
MemoryMax=10%
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
```

**Root oneshots** (the only code that runs as root; provisioning §4.4):

| Unit | Runs | Ordering / condition |
|---|---|---|
| `ever-nft.service` | loads the `inet ever_egress` nftables table (provisioning §6.3) | before `network-online.target`; always |
| `ever-agent-enroll.service` | `ever-instance-agent enroll` (§3.2): reads the server id, generates the key on tmpfs, enrolls, renders `config.toml`, brings tailscaled up, deletes `enroll.toml`, hands the identity files to `ever-agent` (0600) | `ConditionPathExists=/etc/ever-instance-agent/enroll.toml` |
| `ever-srv-unlock.service` | `ever-instance-agent unlock` (§2.2): opens the LUKS mapping of the data volume with the `volume` key from the secrets edge | `After=ever-agent-enroll.service tailscaled.service`; `ConditionPathExists=/run/ever-instance-agent/tls/cert.pem` |
| `srv.mount` + bind-mount units | mount `/dev/mapper/srv` on `/srv` (`nodev,nosuid,nofail`) and the bind mounts of provisioning §8.1 | `Requires=`/`After=ever-srv-unlock.service` |
| `ever-instance-agent-rollback.service` | `…/previous/ever-instance-agent rollback` (§10.3) | `OnFailure=` of the supervisor |

**Boot order and the data volume.** `srv.mount` is `nofail`, so it is not ordered before
`local-fs.target`: /srv opens only after enrollment and the network. Ordered before it, the mount closed an
ordering cycle (`local-fs.target` → `sysinit.target` → `ever-srv-unlock.service` → `srv.mount`), and systemd
broke it at every boot by dropping start jobs, `apparmor.service` and `local-fs.target` among them. So a
boot goes on when /srv is not mounted, and nothing may then write to the bare `/srv` on the root disk, which
is not encrypted. Every unit that reads or writes under /srv, directly or through the bind mounts from it
(`/home/agent`, the runtime's transcripts and recordings), sets `RequiresMountsFor=/srv`: the supervisor, the
rollback, `ever-harness@.service` (every harness run and the tmux server, which runs as one), `ever-srv-layout`,
`ever-srv-binds`, `ever-works-node` and the drop-in for the user manager of `agent` (rootless Docker). With
/srv missing none of them starts. Anything else is refused by the directories themselves: the image's last
build step (`seal-mount-points.sh`) leaves `/srv`, `/home/agent`, `/var/lib/ever-instance-agent` and its
`transcripts` and `recordings` empty but for the two leaves, and immutable (`chattr +i`, image test IT-18).
The volume and the binds mount over them; a write to one while /srv is closed fails with EPERM, even as root.
`ever-srv-unlock.service` opens the volume and so comes before it;
enrollment and the egress proxy do not use /srv. The five units that start the runtime's binary (supervisor,
enroll, unlock, egress, rollback) are also `After=apparmor.service`: their profile attaches to no path (below),
so a unit started before the policy is loaded would fail.

`ever-harness@.service` (one per task run): `User=agent`, `RequiresMountsFor=/srv` and
`Requires=`/`After=ever-srv-binds.service` (its `/home/agent` is the volume's), `ProtectSystem=strict`, `NoNewPrivileges=yes`,
`PrivateTmp=yes` (the harness's sandbox needs a writable `/tmp`), `PrivateDevices=yes`,
`RestrictSUIDSGID=yes`, `MemoryMax=85%`, `TasksMax=4096`,
`ReadWritePaths=/srv/workspace /srv/work /home/agent /srv/state/cache /srv/state/tmp
/run/ever-instance-agent/runs` — **without** `/srv/memory`, which stays read-only for `agent` (all
writes go through `memory_write`, §6.6). It starts `ever-instance-agent harness-shim
--run %i`, with the run id passed through `/run/ever-instance-agent/runs/%i.json`. This unit definition
is the authority for the harness; provisioning §4.4 installs it as written here.

The unit also sets `AppArmorProfile=ever-harness`: the harness side (the shim and everything it starts)
has an AppArmor profile of its own (`deploy/docker/agent-base/files/apparmor/ever-harness`). Beyond the
runtime's rules it allows only `userns` (and the id maps of that namespace): the harness sandboxes the
agent's commands with bwrap, which needs a user namespace. It also has the flag `attach_disconnected`:
bwrap writes its uid map through a `/proc` it opened before it entered its new mount namespace, a path
AppArmor cannot name from there and refuses, even in complain mode, without that flag. The runtime's profile
has the narrow form of that flag, `attach_disconnected.path=/att/ever-instance-agent/`. Each unit that
starts the runtime has a mount namespace of its own, and systemd's notify socket lies outside it, so
without the flag the supervisor's READY was refused and its unit failed. With it, such a name starts
with a prefix no real path has, and enforce will allow only `/att/ever-instance-agent/systemd/notify`.
The runtime's profile (`deploy/docker/agent-base/files/apparmor/ever-instance-agent`) has no `userns`,
because the runtime holds the machine's credentials and supervises everything else, and unprivileged
user namespaces are the most common way into a kernel exploit. Both load in complain mode until a
release switches them to enforce with the rules the machine test (`instance-agent-e2e`) has shown them
to need.

The runtime's profile names, with `ix` and an exact path, every program the runtime starts itself:
`systemctl` (the systemd launcher), each runtime's `--version` (its binary, and for codex `env`, `node` and
the native binary), `tailscale` (enroll), and `env`, `script`, `sh`, `sudo` and `tmux` (the operator's
attach). The profile's header lists each with its caller. Under `NoNewPrivileges` a program it has no rule
for is refused even in complain mode, because starting it would move to a new label; `ix` keeps the label.

**Both profiles attach by name only, never by path.** Every unit that starts the runtime's binary sets
`AppArmorProfile=ever-instance-agent` (`ever-instance-agent.service`, `ever-agent-enroll.service`,
`ever-srv-unlock.service`, `ever-egress.service`, `ever-instance-agent-rollback.service`), the operator's
sudoers rule sets `APPARMOR_PROFILE=ever-instance-agent` for `attach`, and `ever-harness@.service` sets
`AppArmorProfile=ever-harness`. A unit or rule that starts the binary without naming a profile runs it
unconfined, so a new one must name it too. Why not by path: the shim is the runtime's own binary. With
`NoNewPrivileges`, systemd puts a unit under its profile stacked on `unconfined`
(`ever-harness//&unconfined`). That part mediates nothing but still attaches by path at every exec, so when
the harness's unit started the binary, it became the runtime's profile (`ever-harness//&ever-instance-agent`),
which allows only what both allow, so bwrap lost its user namespace. A copy or a hard link of the binary
for the shim would avoid that, but it would have to be kept identical across every release and rollback.
The path bought little: whoever can start the binary outside our units already runs code as that user,
and the binary alone gives them nothing more. What the harness side runs of the binary (`hook`,
`mcp-serve`, `mcp-exec`, `watch`, `takeover-exec`, in the harness's unit or the tmux server's) stays
under `ever-harness`; what the supervisor runs of it (`selftest` of a new release, §10.3) stays under
`ever-instance-agent`.

The polkit rule (`/etc/polkit-1/rules.d/50-ever-agent.rules`) allows the `ever-agent` user to
call `org.freedesktop.systemd1.manage-units` only for unit names matching
`^ever-harness@[a-z0-9_]+\.service$`.

Notes:
- **Why the supervisor can be this locked down.** It runs no JIT and no child processes of its
  own: harnesses run in their own units, and git, hooks and MCP connect in over sockets. Its own
  memory is capped at 10 % so a leak cannot starve the harness.
- **Who owns egress.** `nftables` is loaded at boot by the image's `ever-nft.service` (provisioning
  §6.3), not by this binary, so egress is enforced even when the agent is down. The supervisor only receives the
  signed allowlist and hands it to `ever-egress`.
- **Stop behaviour.** On stop, `SIGTERM` makes the supervisor ask each run to stop at a turn
  boundary, persist session references, flush the outbox and exit within 120 s. Harness units
  survive a supervisor restart (§2.1); they are stopped explicitly only on pause, upgrade or
  shutdown.
- **Rollback.** `ever-instance-agent-rollback.service` is `Type=oneshot`, runs as root and calls
  `…/previous/ever-instance-agent rollback`.

### 2.5 Logging

- **Format.** `tracing` writes JSON to stdout, and journald keeps it. Every line carries
  `instance_id`, `boot_id`, `release`, `component`, and `task_id` / `run_id` when known.
- **Redaction.** A redaction layer runs before the formatter. It drops the value of any field
  whose name matches `(?i)(secret|token|password|passwd|credential|api[_-]?key|private[_-]?key|authorization|cookie)`
  and scans string values with the shared secret-pattern set (the gitleaks default rule subset,
  compiled in).
- **Shipping.** Vector ships journald to Ever One's Loki over the tailnet with labels `instance_id`,
  `agent`, `tenant` and `env`. The customer's and provider's names never become labels; Ever Ops
  joins them from its own DB.
- **Transcripts.** Runtime stdout/stderr streams are not logged line by line. Each run's
  transcript goes to `transcripts/<run_id>.jsonl.zst` (mode 0600), is redacted on upload, and is
  kept 90 days (§9.5).
- **Level.** Default `info`. An operator can switch to `debug` for 1 hour with the command
  `log_level` (§7.1). It reverts on its own.
- **Errors.** The runtime does not call the installation's GlitchTip itself (the machine reaches only
  the tailnet services of PS §6.2): panics, adapter errors and failed self-tests become `alert` frames
  (§10.5) and log lines; Ever Ops' and Ever One's services report their own errors to GlitchTip.

## 3. Enrollment protocol

### 3.1 Enrollment token

Provisioning §5.4 is the authority for the exchange. This section adds what the binary must do
and what the servers must check. The token is minted and checked by **Ever Ops** (Runtime API); the
identity material (certificate, Tailscale key, OpenBao role binding) is issued by **Ever One**
through `:issue-identity` (PS §2A.3) after Ever Ops consumed the token.

- **Format.** `etie_` + 43 chars base64url (32 random bytes from the OS CSPRNG; prefix as in
  PS §1). Ever Ops stores only `sha256(token)`, plus `instance_id`, `machine_id`, `expires_at` and `consumed_at`.
- **TTL.** 15 minutes by default (`INSTANCE_ENROLLMENT_TOKEN_TTL_SECS`, floor 60, ceiling 3600).
  The validator reads the same setting, so the expiry an operator sees and the expiry that is
  enforced cannot disagree.
- **Single use.** Consumption is an atomic compare-and-set:
  `UPDATE instance_enrollment_tokens SET consumed_at = now() WHERE token_hash = $1 AND consumed_at IS NULL AND expires_at > now() RETURNING instance_id`.
  The hash is compared in constant time (`subtle`).
- **Binding.** The token is bound to `machine_id` (Ever Ops learns the provider server id and IPv4 from
  the `machine.running` event, PS §2A.4). On Hetzner it is also bound to the server's public IPv4,
  checked against the request's source address. Proxmox has no source-IP binding (provisioning §5.3).
  The image version must match too (`image_mismatch`, checked by Ever One on `:issue-identity`).
- **One error.** Every failure path answers `401 {"error":"enrollment_refused","reason":<code>}`
  with the reason codes of §3.3. The token is checked first and every token failure (unknown, expired,
  consumed) has the same code `token_invalid`, so a caller without a valid token learns nothing else.
  A binding mismatch also raises the needs-a-look item `enroll.binding_mismatch`.
- **Rate limit.** 10 requests per minute per source IP on the public route.

### 3.2 Sequence

```
Worker (instance.provision)        Platform API / Instance CA         OpenBao               Tailscale API           VM (cloud-init → ever-instance-agent)
   │ reserve ins_…, mint token ──────►│ store sha256, ttl                  │                      │                          │
   │ create OpenBao role+policy ─────────────────────────────────────────►│ instance-<id>        │                          │
   │ create server (cloud-init: enroll.toml only) ───────────────────────────────────────────────────────────────────────────►│ boot
   │                                  │                                    │                      │                          │ selftest (provisioning §4.5)
   │                                  │                                    │                      │                          │ gen Ed25519/P-256 key in /run/ever-instance-agent/tls (tmpfs), CSR
   │                                  │◄──────── POST ops-instance.ever.co/v1/instance/enroll {instance_id, machine_id, token,
   │                                  │          image_version, csr, selftest, host_facts} (public HTTPS, no client cert; §3.3)
   │                                  │ check hash/TTL/unused/binding/source IP/state; CAS-consume
   │                                  │ sign CSR (pki_instances/sign/instance: CN ins_<id>, SAN URI:spiffe://one.ever.co/instance/<id>, ttl 7d)
   │                                  │ mint tailnet auth key ─────────────────────────────────────────────────►│ (tag:agent-instance +     │
   │                                  │                                    │                      │  tag:ai-p-<tenant>,      │
   │                                  │                                    │                      │  single-use, 15 min)     │
   │                                  │──── 200 + Ever-Signature (Ed25519) {client_cert, ca_chain, tailscale_auth_key, bao_role,
   │                                  │          tailnet_endpoints, release {…}, volume {encryption, device_hint?},
   │                                  │          egress_policy (signed), fleet {code, hub}, telemetry, mode, managed,
   │                                  │          gate_mode, gate {…}, retention_days, agent_pin} (§3.3) ──────────────►│
   │                                  │                                    │                      │                          │ verify Ever-Signature with the baked key
   │                                  │                                    │                      │                          │ write config.toml; hand egress_policy to ever-egress
   │                                  │                                    │                      │◄── tailscale up ─────────│ --auth-key … --hostname=ag-<short10> --ssh
   │                                  │                                    │                      │                          │   --accept-dns=true --advertise-tags=tag:agent-instance,tag:ai-p-<tenant>
   │                                  │◄──────────── volume key lease (mTLS, tailnet) ── cryptsetup open/format /srv ─────│ (provisioning §8.2)
   │                                  │                                    │◄──────────── cert login via bao-edge ───────────│ (mTLS, role instance-<id>)
   │                                  │◄──────────────── WSS link hello (mTLS over tailnet) ───────────────────────────────────│
   │                                  │ check `tailscale whois` source = this instance's device; set bao token_bound_cidrs
   │                                  │                                    │                      │                          │ enroll the Ever Works Fleet node with fleet.code
   │                                  │                                    │                      │                          │ fetch the bundle through Ever Ops, verify sha256 + ed25519
   │                                  │                                    │                      │                          │ install MCP + toolchains, render configs
   │                                  │                                    │                      │                          │ smoke eval (§10.4)
   │                                  │◄──────── instance.ready {release, smoke: passed, durations} ──────────────────────────│ delete enroll.toml
   │◄── outbox: instance.ready ───────│ state → ready
```

**Who is who in the diagram.** "Worker (instance.provision)" is Ever Ops'
`instance.provision` plus Ever One's `machine.provision` (PS §7.0). "Platform API / Instance CA"
is Ever Ops' Runtime API for the token check and the response signature, and Ever One's
`:issue-identity` for the CSR signing (`pki_instances`), the Tailscale auth key and
`token_bound_cidrs`. "OpenBao" and "Tailscale API" are Ever One's. The volume key lease goes to the
secrets edge (Ever One), not to the controller, and is made by the root `unlock` oneshot (§2.4), not by
the supervisor. The WSS link and `instance.ready` go to the controller (Ever Ops).

If enrollment fails for good (401, or `enrolling` lasts more than 20 min), the instance goes
`failed` (§8). Recovery is an operator `reenroll`: a new token, typed on the VM through Tailscale
SSH if the VM ever joined, otherwise through a rebuild.

### 3.3 Enrollment request, response and instance identity

**The enrollment exchange — the one definition.** PS §5.4 (who issues what),
Ever Ops' API and every controller refer to this block; nobody else defines the bodies.

`POST https://ops-instance.ever.co/v1/instance/enroll` (Ever Ops; another controller's public enrollment
base for its instances), public HTTPS, no client certificate, `Content-Type: application/json`, 10
requests per minute per source IP:

| Request field | Meaning |
|---|---|
| `instance_id` | from `enroll.toml` |
| `machine_id` | from the backend metadata / SMBIOS serial / pod UID mapping, as recorded by Ever One |
| `token` | the one-time `etie_…` enrollment token, **in the body** (never in a header or URL) |
| `csr` | PEM CSR for a key generated on tmpfs (Ed25519 or P-256), CN `ins_<id>` |
| `image_version` | `/etc/ever-instance-agent/image-version` |
| `selftest` | the image tests' and `doctor`'s summary (PS §4.5) |
| `host_facts` | `{provider_server_id, boot_id, backend, isolation, arch, vcpu, mem_mb, disk_gb, ts_hostname, agent_version, instance_proto_version}` |

Response `200`, signed (`Ever-Signature`: Ed25519 over the canonical JSON with the controller's
enrollment-response key, whose public half is baked into the image, PS §4.3):

| Response field | From | Meaning |
|---|---|---|
| `client_cert`, `ca_chain` | Ever One (`:issue-identity`) | the 7-day certificate, URI SAN `spiffe://one.ever.co/instance/<id>` |
| `bao_role` | Ever One | `instance-<id>`: the runtime's **certificate login** at the secrets edge (§4.3); no secret travels in the response for it |
| `tailscale_auth_key` | Ever One | single-use, 15 min, tags `tag:agent-instance` + `tag:ai-p-<tenant>` |
| `tailnet_endpoints` | both | `link_url`, `api_url` (controller), `llm_url`, `bao_url` (Ever One) |
| `volume` | Ever One | `{encryption: luks, device_hint}` (VM guests: the root `unlock` step runs) or `{encryption: csi}` (`sandbox` pods: nothing to unlock, §11.7) |
| `egress_policy` | controller | the signed allowlist document (agent and client sets; Ever One's base sets ship with the image) |
| `fleet` | controller | `{code, hub}` for the Ever Works Fleet node (§12) |
| `release` | controller | `{agent_slug, version, bundle_url, sha256, signature}` (§10.2) |
| `mode`, `managed`, `gate_mode`, `gate` | controller | as §2.3: `gate {trusted_action_kinds, production_deploy_approved, deploy_envs, deploy_consents, waiver_ref}` (§7.4) |
| `retention_days`, `telemetry`, `agent_pin` | controller | informational retention, log/metrics settings, the runtime binary pin (§10.3) |

Errors: always `401 {"error":"enrollment_refused","reason":<code>}`; `429` with `Retry-After` for the
rate limit. Reason codes: `token_invalid` (unknown, expired or consumed — one code), `binding_mismatch`
(server id or, on Hetzner, source IPv4), `image_mismatch`, `instance_state` (the instance is not
enrollable), `identity_unavailable` (Ever One's `:issue-identity` failed; retry with a new token). The
same set is used by `:rejoin` re-enrollments.

- **Identity.** `instance_id` is a bare UUIDv7 minted by Ever Ops (no prefix). The certificate's URI SAN
  `spiffe://one.ever.co/instance/<instance_id>` is the only identity Ever Ops and Ever One trust on mTLS
  routes. A Tower middleware in Ever Ops' Instance API (and the same check in bao-edge and the inference
  gateway) maps it to the instance after checking that:
  1. the chain leads to the Instance CA (an intermediate whose root is kept offline);
  2. the certificate serial is in `instance_credentials` (the current serial, or the previous one
     within its overlap window); Ever One owns the serial list, and Ever Ops keeps a copy fed by the
     `machine.identity_issued` events and `MachineView.identity` (Q-NEW-I13);
  3. the instance is not `revoked`, `destroyed` or `archiving` (archiving instances may only flush
     their outbox).
- **Key storage.** The key never leaves the VM. Per provisioning §5.4/§8.1 it lives on tmpfs at
  `/run/ever-instance-agent/tls/key.pem` (owner `ever-agent`, 0600). No TPM in v1.
- **Consequence: identity does not survive a reboot.** Resume after a pause and the hibernate
  recreate (provisioning R2b) run with a fresh enrollment, so they are fine. A plain reboot of a
  running VM (kernel crash, provider maintenance) leaves the agent with no key, so it cannot
  re-authenticate. On Hetzner there is also no second token delivery, because user-data is fixed
  at server creation. The fix is the `:rejoin` path (Q-NEW-I7; provisioning §2A.3 and
  §8.1): Ever Ops sees "boot changed + link silent + machine running", mints a fresh token and
  calls `:rejoin`; Ever One delivers it through the backend's `deliver_enrollment()` (PS §3.1: Tailscale
  SSH as the break-glass identity, the Proxmox guest agent, or a new Secret on Kubernetes) and the root
  `enroll` oneshot (on `sandbox` pods, `run --init` itself, §11.7) re-enrolls. A rescheduled or
  restarted `sandbox` pod is the same case. Only if that fails
  does Ever Ops mark the instance `failed (reboot_lost_identity)` for a rebuild.

### 3.4 Key and credential rotation

| Credential | Lifetime | Rotation | On failure |
|---|---|---|---|
| mTLS cert + key | **7 days** (provisioning §5.4) | at **⅔ of its lifetime** (≈ 4.7 days), `POST /v1/instance/cert/renew` (controller, relayed to Ever One's `:renew-identity`) over the current mTLS with a CSR for a **new** key. The previous serial stays valid until it expires | retry with backoff (30 s … 10 min); alert `cert.expiring` at < 24 h left; after expiry the link is refused → `failed` → `:rejoin` or operator `reenroll` |
| OpenBao token | 1 h TTL, max 24 h | renewed at 50 % TTL (`auth/token/renew-self`); after max TTL, a fresh cert login | §4.3 |
| Inference gateway token | 24 h | the inference gateway writes a new KV version daily (IG §3.1); the instance agent re-reads it every hour and on any 401 from the gateway | relay returns 503 to the runtime; alert `secrets.lease_failed` |
| GitHub installation tokens | ≤ 1 h (GitHub-defined) | minted on demand (§5.1) | git operation fails with a clear message; task retry |
| Tailscale node key | tagged node, no expiry | rotated by `reenroll` | — |

**Forced rotation** happens on operator change, on suspected compromise and at offboarding. The
Ever Ops staff action `POST /v1/staff/instances/{id}/rotate` calls Ever One's `:rotate-identity`
(PS §2A.3), which does steps 1–3, and then Ever Ops does step 4:
1. denylists every current serial;
2. revokes the OpenBao role's tokens (`auth/token/revoke-accessor` for each accessor recorded at
   login);
3. rotates the KV items (and asks the inference gateway for a new token);
4. sends `instance.command rotate` with the `rotate_nonce` Ever One returned.

The instance agent then renews its certificate with a new key. That call is allowed for 10
minutes with a one-shot `rotate_nonce` from the command, which proves the caller holds the old
key, and both sides log it as `instance.rotated`.

### 3.5 Revocation (the per-instance kill switch at the identity level)

`POST /v1/staff/instances/{id}/revoke` (Ever Ops) calls Ever One's `:revoke` (PS §2A.3), which:
- denylists all serials;
- deletes the OpenBao role and policy;
- deletes the Tailscale device;
- applies a deny-all network edge to the machine through the backend's `isolate_network(DenyAll)` (PS
  §3.1: a deny-all Hetzner firewall, the Proxmox VM firewall, or a deny-all Kubernetes network policy);
- revokes the inference gateway token (instance kill, IG §3.2);

and Ever Ops then marks the instance `failed (revoked)`.

The VM keeps running, isolated, for forensics. Destroying it is a separate step (Ever Ops calls
`:destroy`) under the same rule as every agent machine: only after a verified workspace export kept
for the engagement's `retention_days`, with an audit record (PS §3.2, §7.8). The revoked runtime can no
longer export over the link, so until `group:sec-admins` makes that export through break-glass the
machine stays isolated and is not destroyed.

## 4. Secrets lease

### 4.1 What the VM may hold vs never

| May hold (and where) | Never on the VM |
|---|---|
| Instance mTLS key + cert (`/run/ever-instance-agent/tls/`, tmpfs, `ever-agent` 0600) | Model-provider API keys (Anthropic, OpenAI, Google), which only the inference gateway holds |
| LUKS volume key: only in memory during `cryptsetup open`, wiped right after (provisioning §8.2) | |
| OpenBao token (supervisor memory only) | Client chat and tracker tokens (Slack, Telegram, Discord, Linear, Plane, e-mail) |
| Inference gateway token `etlp_…` (supervisor memory only; children never see it; prefix as in PS §1) | The GitHub App private key, PATs, or any GitHub token with write scope beyond `contents` |
| GitHub installation tokens, ≤ 1 h, repo-scoped (supervisor memory cache; handed to git per request) | Client production credentials, cloud provider keys, Stripe keys |
| MCP server secrets listed in `tools/mcp.toml` `secrets` (memory; passed only into that server process's env; leased from Ever Ops, §4.2) | Operator credentials, other instances' material, OpenBao tokens of any other role, anything of another provider |
| Tailscale node state (`/var/lib/tailscale`, managed by tailscaled) | Anything in the agent repo or the client memory repo that looks like a secret (blocked by gitleaks) |

Secrets are never written to disk (the identity lives on tmpfs), never placed in a child's environment
(except the MCP rule above) and never logged (§2.5).

### 4.2 Lease items

Secrets reach the VM by two paths, split by owner (§0A):

**(a) Secrets edge → OpenBao or Ever One's built-in backend (Ever One-owned items).** The KV v2 mount
is `kv-instances`, path `kv-instances/data/<instance_id>/<item>` (the built-in backend serves the same
addresses, PS §2D). Ever One's services write the items; the instance agent only reads them.

| Item | Fields | Writer | Used by |
|---|---|---|---|
| `llm` | `token`, `issued_at`, `expires_at` | the inference gateway, which **mints** and rotates it daily (IG §3.1) | relay → inference gateway |
| `relay` | `allowed_models` override, `budget_overrides` | the inference gateway, from the policy layers Ever Ops registered (engagement-level routing exclusions from the provider's terms; IG §4.1); also mirrored in `config.update` | relay |
| `volume` | `key` | the provisioner (PS §8.2) | LUKS unlock at boot, by the root `unlock` oneshot only (§2.4); VM guests only (`sandbox` pods: CSI encryption, §11.7) |
| `archive` | age public recipient | the provisioner (PS §8.4) | `data_export` |

**(b) Runtime API secret lease → Ever Ops (Ever Ops-owned items only).**
`POST {api_url}/v1/instance/secrets/lease` (mTLS) with `{item: "mcp/<server>"}` returns
`{item, values: {<secret_name>: <value>}, expires_at}`, a short-lived lease the supervisor keeps in memory
only; an item outside the release's `tools/mcp.toml` is `403 item_not_allowed`. The route never carries
the inference token (path a) or anything of Ever One's. GitHub tokens and upload URLs have their
own routes:

| Item | Fields | Owner | Used by |
|---|---|---|---|
| `mcp/<server>` | `<secret_name>: <value>` for each name in `tools/mcp.toml` | Ever Ops, from the **provider's** own tool accounts (each agency's) | the named MCP server process |
| GitHub installation tokens | `token`, `expires_at` | Ever Ops connector gateway (`/v1/instance/github/token`, §5.1) | git credential helper, `gh` shim |
| upload URLs | presigned, single-use | Ever Ops (diary, transcripts, recordings) or Ever One via Ever Ops (exports, PS §7.6) | §9.4, §12, exports |

Leases of path (b) last ≤ 1 h, are renewed at 50 %, and are revoked by Ever Ops on pause, rotate and
destroy. Path (b) never touches Ever One's OpenBao (Q-NEW-I12).

### 4.3 OpenBao role per instance

Ever One's provisioner creates these during `machine.provision` (PS §7.3 P3), before the server exists:

```hcl
# policy "instance-0192f4a0-7c3e-7d2a-…"
path "kv-instances/data/0192f4a0-7c3e-7d2a-…/*"     { capabilities = ["read"] }
path "kv-instances/metadata/0192f4a0-7c3e-7d2a-…/*" { capabilities = ["read", "list"] }
path "auth/token/renew-self"               { capabilities = ["update"] }
path "auth/token/revoke-self"              { capabilities = ["update"] }
```

```
bao write auth/cert/certs/instance-0192f4a0-7c3e-7d2a-… \
    certificate=@instance-ca.pem \
    allowed_uri_sans="spiffe://one.ever.co/instance/0192f4a0-7c3e-7d2a-…" \
    token_policies="instance-0192f4a0-7c3e-7d2a-…" \
    token_ttl=1h token_max_ttl=24h \
    token_bound_cidrs="<tailnet IP>/32"      # set when the link first connects
```

**Access path.** The VM never reaches OpenBao's full API. It talks to **`bao-edge`**, an Ever One
reverse proxy on Ever One's tailnet ingress (`tag:platform`) that forwards only these paths:
- `POST /v1/auth/cert/login`
- `GET /v1/kv-instances/data/<id>/*` and `LIST /v1/kv-instances/metadata/<id>/*`
- `POST /v1/auth/token/renew-self`
- `POST /v1/auth/token/revoke-self`

bao-edge also requires the request's client certificate to match the `<id>` in the path (Q-NEW-I1).
On a self-hosted Ever One with the built-in secrets backend, Ever One serves these same paths with the
same certificate login and token semantics (PS §2D), so the runtime does not change.

**Flow.**
1. Log in at boot.
2. Read all items.
3. Renew at 50 % TTL.
4. On a 403, log in again.
5. If login keeps failing for 10 minutes: alert `secrets.lease_failed`, block new task intake, and
   let running tasks continue until the LLM token expires.

At shutdown and on `rotate`, the agent calls `revoke-self`.

### 4.4 Local model relay

Runtimes never hold a credential. They talk to the relay:

| Runtime env (built from scratch, §11.5) | Value |
|---|---|
| `ANTHROPIC_BASE_URL` | `http://127.0.0.1:8787/anthropic/r/<run_id>` |
| `ANTHROPIC_API_KEY` | `ever-local` (a constant, not a secret) |
| `OPENAI_BASE_URL` | `http://127.0.0.1:8787/openai/r/<run_id>/v1` |
| `OPENAI_API_KEY` | `ever-local` |

The relay:
1. Accepts connections only on loopback, from uids `agent` and `eval` and from rootless Docker
   containers, which leave as uid `agent` (§11.2). Peer uid is checked with the nftables
   `meta skuid` rule on the relay port.
2. Takes `run_id` from the path and maps it to (task, model class, allowed model set). An unknown
   or finished `run_id` gets `403 run_unknown`.
3. Checks the requested model against the run's allowed set: every model and fallback of the run's
   class, plus every model of class `cheap`, because runtimes use small models for
   housekeeping. Anything else gets `403 model_not_allowed` and a diary note.
4. Forwards to `llm_url` (Ever One's inference gateway) over mTLS with `Authorization: Bearer <etlp token>` and the headers
   of IG §3.1: `X-Ever-Instance`, `X-Ever-Task-Id`, `X-Ever-Task-Class`, `X-Ever-Run` and `X-Ever-Runtime`
   (`claude-code` \| `codex` \| `openclaw` \| `openhands` \| `ever-zero`; as in IG). Streaming SSE passes
   through. For OpenAI streams it forces `stream_options.include_usage = true`.
5. Reads usage from the responses (Anthropic `message_start` / `message_delta` usage; the OpenAI
   final usage chunk) and emits `Usage` events: model, input, output, cache_read, cache_write,
   and `cost_usd_micros` from the gateway's `X-Ever-Cost-Micros` response header.
6. Keeps a local hourly cost counter per instance (clock hour, UTC). At `warn_ratio` it emits the
   alert `budget.80`. At 100 % it emits `budget.100` and applies `on_exhausted` (§7.3). The **inference
   gateway is authoritative** (it buckets by Ever Ops' working hours, IG §4.3): it answers `429 {"error":"budget_exhausted"}` even if the local
   counter lags. The relay passes that through as a non-retryable error and the supervisor treats
   it as `budget.100`.

## 5. Git and GitHub credentials

### 5.1 Credential helper

The image sets this system git config (root-owned `/etc/gitconfig`):

```ini
[credential]
    helper =
[credential "https://github.com"]
    helper = "!/usr/local/bin/ever-instance-agent git-credential"
    useHttpPath = true
[core]
    hooksPath = /opt/ever-instance-agent/git-hooks
[user]
    useConfigOnly = true
```

The helper protocol (git credential protocol on stdin/stdout):

1. git runs `… git-credential get` as uid `agent` (or `eval`) and writes `protocol=https`,
   `host=github.com`, `path=acme/web.git`.
2. The helper connects to `/run/ever-instance-agent/cred.sock` (mode 0660, group `agentsock`). The
   supervisor checks `SO_PEERCRED`: only `agent` and `eval` are accepted. **`agent` is refused for
   the client memory repo**, which only the supervisor pushes (§6.6, `memory_write`).
3. The supervisor resolves the repo:
   - `acme/web` must be in the instance's workspace repo list (from `task.assign.repos` plus the
     engagement's allowed repos).
   - At least one task must be `briefing` or `working` and own the repo, or the request comes from
     the eval harness.
   - Otherwise it returns `quit=1` and records the diary note `git.denied`.
4. If a cached token for (repo, permission set) has > 10 min left, the supervisor returns it.
   Otherwise it calls Ever Ops' `POST {api_url}/v1/instance/github/token`
   `{"repo":"acme/web","purpose":"git","task_id":"tsk_…"}`. Ever Ops' connector gateway checks the same
   rules server-side and calls GitHub `POST /app/installations/{installation_id}/access_tokens` with
   `{"repositories":["web"],"permissions":{…manifest token_permissions…}}`. It returns
   `{"token","expires_at"}` and writes the audit event `github.token_minted`
   (repo, task, expiry, no token).
5. The helper prints `username=x-access-token`, `password=<token>` and
   `password_expiry_utc=<unix seconds>`. Git ≥ 2.41 honours the expiry.
6. `store` is a no-op. `erase` drops the cache entry.

So every git operation asks for a credential, and the cache only saves a GitHub round-trip
(`cache_tokens = true` by default; setting it to `false` mints one token per operation). Tokens
never touch disk and never enter the environment.

### 5.2 `gh` shim

`/usr/local/bin/gh` is a small wrapper that runs `ever-instance-agent gh-exec -- "$@"`. The real
binary lives at `/usr/lib/ever/gh`. The shim:
- refuses subcommands that write: `pr create|merge|edit|comment|review|close|ready`,
  `issue create|edit|close|comment`, `repo *`, `secret *`, `release create|edit|delete`,
  `workflow run`, and `api` with `-X/--method` other than GET or with `-f/-F` fields. It prints:
  "Writes go through the ever.request_action tool (kind pr.draft, comment.pr, …)." and exits 1;
- gets a token through the same broker with permissions limited to
  `metadata, contents, pull_requests, issues, checks, actions` at `read`. The repo comes from
  `-R`, else from `git remote get-url origin` in the current directory;
- runs the real `gh` with `GH_TOKEN` set for that child only.

### 5.3 Branch-push enforcement

The pre-push hook (`/opt/ever-instance-agent/git-hooks/pre-push`, root-owned) runs
`ever-instance-agent git-pre-push "$1" "$2"`. It reads the ref lines from stdin and asks
`hook.sock` for a verdict. The rules:

| Push | Classified as | Verdict |
|---|---|---|
| `refs/heads/<slug>/…`, fast-forward or new | `branch.push` | allowed if `branch.push` ∈ `auto_approved` (default yes) |
| default branch, or any branch not prefixed `<slug>/` | `branch.push_default` | refused (in the Ever Ops platform floor) |
| non-fast-forward (remote sha not an ancestor of local) | `branch.force_push` | refused |
| deletion (local sha all zeros) | `branch.delete` | refused |
| tags | `repo.settings` | refused |

Every verdict becomes a diary entry and a `task.progress` event.

**Defence in depth**, because uid `agent` could try `--no-verify` or `-c core.hooksPath=`:
1. Runtime policy blocks those commands before they run. For Claude Code, managed
   `permissions.deny` plus the PreToolUse hook deny `git push --force*`, `git push -f*`,
   `*--no-verify*`, `git -c core.hooksPath*`, `git config *hooksPath*` and `git push * :*`.
   OpenHands confirmation mode gets the same deny list (§6.8). Codex has no pre-tool hook, so
   layers 2 and 3 apply to it.
2. Server-side detection: Ever Ops' connector gateway subscribes to the GitHub App `push` webhook for client
   repos. A push by our installation to the default branch, a forced push (`forced: true`) or a deletion
   raises a **high-severity needs-a-look** (`policy.git_violation`), pauses the instance at once
   (`instance.command pause`) and writes an audit event.
3. Onboarding asks the client to protect the default branch, with no bypass for the agent's GitHub
   App (shared mode: "<Agent> · Ever", bot `<agent-slug>-ever[bot]`; or the provider's own app in
   provider-branded mode) (onboarding checklist).

## 6. Runtime adapters

### 6.1 Trait

```rust
// crates/plugins/agent-runtime/src/adapter/mod.rs
use std::pin::Pin;
use futures_core::Stream;

pub type EventStream = Pin<Box<dyn Stream<Item = AdapterEvent> + Send + 'static>>;

#[async_trait::async_trait]
pub trait RuntimeAdapter: Send + Sync + 'static {
    fn kind(&self) -> RuntimeKind;
    fn capabilities(&self) -> &AdapterCapabilities;

    /// Render configs for a release (prompts, skills, MCP, hooks). Idempotent; called at
    /// install, upgrade and when tampering is detected. Never starts a model call.
    async fn install(&self, release: &ReleaseCtx) -> Result<InstallReport, AdapterError>;

    /// Start (or resume, if `spec.resume` is set) a run for a task. Returns once the harness
    /// process is up and has accepted the brief.
    async fn start_task(&self, spec: TaskSpec) -> Result<RunHandle, AdapterError>;

    /// Deliver a client/operator message to a live or parked run.
    async fn send_message(&self, run: &RunId, msg: RunMessage) -> Result<MessageDelivery, AdapterError>;

    /// The single event stream of a run. May be called once per RunHandle; ends after `Exited`.
    fn stream_events(&self, run: &RunId) -> Result<EventStream, AdapterError>;

    /// Prepare an operator session on a run (tmux targets, take-over command line).
    async fn attach_session(&self, run: &RunId, mode: AttachMode) -> Result<SessionAttach, AdapterError>;

    /// Stop a run. `AtTurnBoundary` waits ≤ `grace` for the current turn, then interrupts.
    async fn stop(&self, run: &RunId, mode: StopMode) -> Result<StopOutcome, AdapterError>;

    async fn health(&self) -> AdapterHealth;
}
```

### 6.2 Types

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeKind { ClaudeCode, Codex, Openclaw, Openhands, EverZero /* reserved, §6.10 */ }

pub struct AdapterCapabilities {
    pub streaming_events: bool,
    pub mid_run_messages: MidRunMessages,     // Native | AtTurnBoundary | ResumeOnly
    pub resume: bool,
    pub pre_tool_policy: bool,                // can block a tool call before it executes
    pub mcp: bool,
    pub native_skills: bool,
    pub sandbox: SandboxKind,                 // VmUser | RootlessDocker
    pub interactive_takeover: bool,
    pub usage_source: UsageSource,            // Relay (always) | RelayAndRuntime
    pub providers: &'static [Provider],       // which model providers the harness can call
}

pub struct TaskSpec {
    pub task_id: TaskId,
    pub run_id: RunId,                        // new ULID per attempt
    pub class: ModelClass,                    // plan | code | review | chat | cheap
    pub model: ModelId,                       // first usable for this runtime (§6.3)
    pub fallbacks: Vec<ModelId>,              // usable ones only
    pub brief: RenderedBrief,                 // system additions + first user message
    pub workdir: Utf8PathBuf,                 // /srv/work/<task_id>/<owner>__<repo>
    pub extra_dirs: Vec<Utf8PathBuf>,         // /srv/memory (read-only)
    pub resume: Option<SessionRef>,
    pub limits: RunLimits,                    // max_turns, wall_timeout, idle_timeout
    pub env: ScrubbedEnv,                     // §11.5; adapter may only add allowlisted keys
}

pub struct RunHandle { pub run_id: RunId, pub pid: u32, pub session: Option<SessionRef>, pub tmux_target: String }

pub enum RunMessage {
    Client { thread_id: String, author: String, text: Untrusted<String> },
    Operator { author: String, text: String, kind: OperatorNoteKind }, // Instruction | Feedback | Answer
    ActionResult { action_id: ActionId, status: ActionStatus, note: Option<String> },
}
pub enum MessageDelivery { Injected, QueuedForTurnBoundary, QueuedForResume }

pub enum AdapterEvent {
    Started { session: Option<SessionRef> },
    TurnStarted { turn: u32 },
    AssistantText { chars: u32 },             // text itself goes to the transcript, not the event bus
    ToolCall { name: String, summary: String },
    ToolResult { name: String, ok: bool },
    FileChanged { path: Utf8PathBuf, op: FileOp },
    Commit { repo: String, sha: String, subject: String },
    McpCall { tool: EverTool, request_id: String },   // from the `ever` server (§6.6)
    Usage(UsageSample),                       // runtime-reported; relay samples are authoritative
    TurnEnded { turn: u32 },
    Idle,                                     // harness waiting for input
    Error { kind: AdapterErrorKind, retryable: bool, fingerprint: u64, message: String },
    Exited { code: Option<i32>, signal: Option<i32> },
}

pub enum AttachMode { View, Drive, Takeover }
pub struct SessionAttach { pub tmux_socket: Utf8PathBuf, pub target: String, pub takeover_cmd: Option<Vec<String>> }
pub enum StopMode { AtTurnBoundary { grace: Duration }, Interrupt, Kill }
pub enum StopOutcome { Stopped { session: Option<SessionRef> }, AlreadyExited }
pub struct AdapterHealth { pub ok: bool, pub version: String, pub compat: CompatStatus, pub detail: Vec<HealthCheck> }

#[derive(thiserror::Error, Debug)]
pub enum AdapterError {
    #[error("runtime version {0} not in compat table")] Incompatible(String),
    #[error("spawn failed: {0}")] Spawn(String),
    #[error("protocol: {0}")] Protocol(String),
    #[error("run {0} unknown")] UnknownRun(RunId),
    #[error("capability not supported: {0}")] Unsupported(&'static str),
}
```

`Untrusted<T>` is a newtype. It can only be rendered through
`Untrusted::wrap(source) -> "<untrusted source=…>…</untrusted>"`, so client text can never reach a
prompt unwrapped.

### 6.3 Shared mounting rules (all adapters)

- **The release.** The bundle is unpacked to `/srv/agent/releases/<slug>@<ver>/`, owned by root,
  mode 0755, files 0644, scripts 0755. `/srv/agent/releases/current` is a symlink to it.
- **Rendered prompt.** `install()` renders `prompts/common/system.md`, overridden by
  `prompts/<runtime>/system.md`, with `AGENT.md` in it, to
  `/srv/agent/runtime/<runtime>/system.md` (root-owned, read-only to `agent`). The brief is
  rendered per task from `brief.md.j2`.
- **Skills** (runbooks included) are exposed read-only (symlinks into the release) wherever the
  runtime loads skills. Where it has no skills loader, an index of `name` + `description` + path
  is appended to the system prompt, and the agent reads the files on demand.
- **MCP config** is rendered from `agent.lock.json.mcp`. It always includes `ever` (§6.6). Servers
  run from `/opt/ever-mcp/<name>@<ver>/`, installed and integrity-checked at install time with
  network access only during install.
- **Model resolution.** For each class, take `[model] + fallbacks` filtered to the providers the
  adapter can call (`capabilities.providers`). The first one is `model`; the rest are
  `fallbacks`. An empty list makes `install()` fail with `class_unusable_by_runtime`; the agent
  repository's validator prevents that at authoring time.
- **Tamper check.** At every `start_task`, the adapter re-hashes the rendered files in the agent's
  home that `agent` could modify (`~/.claude/CLAUDE.md`, `~/.claude/skills`, `~/.codex/*`). On a
  mismatch it re-renders and writes the diary note `runtime.config_tampered`.

### 6.4 `claude-code` adapter

**Driver `cli` (default).** Each attempt spawns, as uid `agent` in its own process group, with
cwd = `workdir` and the run's tmux window 1 as the place an operator can look:

```
claude -p \
  --input-format stream-json --output-format stream-json --verbose \
  --model claude-sonnet-5-5 [--fallback-model claude-opus-5-5] \
  --permission-mode acceptEdits \
  --max-turns 250 \
  --mcp-config /srv/agent/runtime/claude-code/mcp.json --strict-mcp-config \
  --append-system-prompt-file /srv/agent/runtime/claude-code/system.md \
  --add-dir /srv/memory \
  [--resume <session_id>]
```

- **Brief and messages.** The brief is the first `{"type":"user",…}` line written to stdin. Later
  messages are further stdin lines (`AtTurnBoundary`). Interrupt is a stream-json control
  request where the compat table says the version supports it; otherwise `SIGINT` to the process
  group.
- **Events.** stdout lines map to `AdapterEvent`: `system/init` → `Started{session_id}`;
  `assistant` blocks → `AssistantText`/`ToolCall`; `user` tool results → `ToolResult`; `result` →
  `TurnEnded`/`Idle` plus usage.
- **Managed settings.** `/etc/claude-code/managed-settings.json` is root-owned and takes
  precedence over user settings. It holds:
  - `disableBypassPermissionsMode: "disable"`;
  - `permissions.deny`: the git patterns from §5.3, plus `Read(/var/lib/ever-instance-agent/**)`,
    `Read(/etc/ever-instance-agent/**)` and `Bash(curl * | sh)`;
  - hooks that call `ever-instance-agent hook <event>`:

| Hook | Matcher | What the instance agent does |
|---|---|---|
| `SessionStart` | — | returns `additionalContext`: the client memory index (file list + `MEMORY.md` head) and the task id |
| `PreToolUse` | `*` | policy verdict through `hook.sock` (the §7.4 classification for this instance's gate mode): deny forbidden Bash patterns, deny MCP tools that need approval (in `tools_approval`) with the reason "queued for approval; continue other work", allow the rest. JSON output `hookSpecificOutput.permissionDecision` = `allow` \| `deny` |
| `PostToolUse` | `Edit\|Write\|MultiEdit\|Bash` | `FileChanged` / `Commit` detection for the diary (commits are found by comparing `git rev-parse HEAD` before and after) |
| `Stop` | — | if the task has not called `ever.task_done` / `ask_*`, returns `{"decision":"block","reason":"Finish with ever.task_done, or ask with ever.ask_operator / ever.ask_client."}`, at most twice per run, then lets it stop (→ stalled handling) |
| `PreCompact` | — | diary note `context.compacted` |

- **Files.** Rendered `CLAUDE.md` = `AGENT.md` + Communication style; it goes into the managed
  memory file `/etc/claude-code/CLAUDE.md`. Skills are symlinked into `/home/agent/.claude/skills/`.
  Subagents from `runtimes/claude-code/subagents/` go to `/home/agent/.claude/agents/`, with their
  `model` field rewritten to the routed class model.

**Driver `sdk`.** `ever-cc-bridge` is a pinned Node 26 sidecar using
`@anthropic-ai/claude-agent-sdk`'s `query()` with streaming input, `resume` and a `canUseTool`
callback that calls `hook.sock`. It speaks the same JSON-lines event schema as the CLI driver, so
the adapter code above it is identical. Use it when a control the CLI lacks is needed, such as a
synchronous permission decision for the operator queue (Q-NEW-I3). It ships in the image; there
is no `npm install` at runtime.

### 6.5 `codex` adapter

`CODEX_HOME=/home/agent/.codex`. `config.toml` is rendered by `install()` from
`runtimes/codex/config.fragment.toml`, with these keys always set by the agent:

```toml
model_provider = "ever"
model = "gpt-5-codex"
approval_policy = "never"
sandbox_mode = "workspace-write"
[sandbox_workspace_write]
network_access = true            # egress is governed by nftables (§11.2), not by Codex
[model_providers.ever]
name = "Ever relay"
base_url = "http://127.0.0.1:8787/openai/r/RUN_ID/v1"   # rewritten per run through env (see below)
env_key = "OPENAI_API_KEY"
wire_api = "responses"
[mcp_servers.ever]
command = "/usr/local/bin/ever-instance-agent"
args = ["mcp-serve", "--run", "RUN_ID"]
```

Because the base URL is per run, the adapter passes it with `-c model_providers.ever.base_url=…`
and the MCP args with `-c mcp_servers.ever.args=[…]` on each call.

- **Start:** `codex exec --json --cd <workdir> --model <m> -` with the brief on stdin.
- **Resume:** `codex exec resume <session_id> --json -`.
- **Global instructions:** `~/.codex/AGENTS.md`, rendered. The client repo's own `AGENTS.md`, if
  present, is client data, and Codex also reads it. That is acceptable: it is the client's
  convention file.
- **Skills:** `~/.codex/skills/` if the compat table says the version supports skills; otherwise
  the index fallback (§6.3).
- **Mid-run messages:** `ResumeOnly`. A message is queued. An urgent one (operator `Instruction`)
  stops the run at turn boundary and resumes it with the message.
- **Pre-tool policy:** none, so §5.3 layers 2–3 and the egress firewall carry the weight.

### 6.6 The `ever` MCP server (the agent's only way out)

`ever-instance-agent mcp-serve --run <run_id>` is a stdio MCP server that each runtime starts. It
proxies to the supervisor over `mcp.sock` (peer uid checked, `run_id` bound to the caller's
process tree). The server is named `ever`, so Claude Code shows the tools as
`mcp__ever__<tool>`; docs write `ever.<tool>`.

| Tool | Input | Effect | Returns |
|---|---|---|---|
| `request_action` | `{kind, target, payload, reason}`, where `kind` comes from the agent repository's action vocabulary and `target` is e.g. `{repo, pr_number}`, `{channel_ref, thread_id}`, `{issue_ref}` or `{env}` (deploys) | policy classification per §7.4 (operated or automated, gate mode, `[gate]`): `auto_approved` → sent to the gateway as `action.request{mode:"execute"}`; a gated kind → `action.request{mode:"approve", approver}` (needs-a-look or buyer approval), or `execute` where the gate mode allows it (logged); `forbidden` → refused locally and raises `policy.forbidden_attempt` | `{status: "executed"\|"queued"\|"refused", action_id, result?}`. Queued results arrive later as `RunMessage::ActionResult` |
| `ask_client` | `{question, options?, thread_ref?}` | `message.reply` action through the policy (operated: normally queued for the operator; automated: per the gate mode, §7.4); the task → `waiting_client` after the current turn | `{status:"asked"}` with the instruction "end your turn now" |
| `ask_operator` | `{question, severity: "info"\|"blocking"}` | needs-a-look item; `blocking` → the task goes `waiting_operator` | `{status:"asked"}` |
| `report_progress` | `{text, percent?}` | `message.progress` / `comment.progress` action (auto-approved by default), rate-limited to 1 per 10 min per task | `{status}` |
| `diary_note` | `{text}` | internal diary note, operator-visible only | `{ok}` |
| `memory_write` | `{path, content, mode: "replace"\|"append", reason}` | checks the path is under the agent's allowed subtree or a shared file listed in `memory/README.md`; enforces size caps; redacts; runs gitleaks; commits as the agent identity; the supervisor pushes (batched every 5 min) | `{ok, commit}` or `{error}` |
| `get_task` | `{}` | — | brief + thread messages, untrusted parts wrapped |
| `task_done` | `{outcome: "completed"\|"needs_review"\|"blocked", summary, artifacts: [{kind:"pr"\|"commit"\|"doc", ref}]}` | the task → `review` or `done` (§7.2) | `{status}` |

**Platform name in buyer-facing text.** Everything that leaves through `request_action`,
`ask_client` or `report_progress` ends up in the buyer's tools, and the runtime itself adds fixed text
there only in a few places (approval-pending, paused and budget notices). Any such text the runtime
emits names the platform **"via Ever"** only — never "Ever Ops", "Ever One", "Ever", the runtime's or the
harness's name; the rendered system prompt (§6.3) carries the same rule for the agent's own wording. The
runtime never composes the AI disclosure itself (it does not know the provider's name, B9): the connector
gateway adds "…an AI agent operated by {provider} via Ever…" and the shared "<Agent> · Ever" identities.

### 6.7 `openclaw` adapter (under these constraints)

OpenClaw is selectable from day one **only under the security constraints below**. The adapter refuses to start, and the instance refuses OpenClaw tasks
(`runtime.unhealthy`, §10.5), if any constraint is not met:
- a pinned version ≥ 2026.10.6 that has been public ≥ 7 days (security fixes excepted, PS Q-NEW-P10),
  present in the adapter's compat table;
- a target with rootless Docker (Hetzner, Proxmox, or Kubernetes in `vm` mode — KubeVirt; never a
  gVisor `sandbox` pod, PS §3.8; Ever Ops requests `machine.isolation: "vm"` for these releases),
  because the sandbox below needs it;
- the Gateway settings, the sandbox and the health checks below, with `openclaw security audit` clean
  of critical and high findings at every start and weekly (§11.6).

OpenClaw runs **one Gateway per instance**, started by the adapter as uid `agent`:
`openclaw gateway` with the config `/home/agent/.openclaw/openclaw.json`. The keys the adapter always
sets:
- `gateway.bind = "loopback"`, `gateway.port = 18789`, and a random per-boot gateway auth token
  that only the adapter knows;
- **every channel disabled**: the connector gateway stays our only door, so OpenClaw is used as
  an agent runtime, not as a chat front door;
- `agents.defaults.sandbox.mode = "all"` with the Docker backend on rootless Docker;
- `tools.agentToAgent` disabled;
- skills loaded only from `/srv/agent/runtime/openclaw/skills` (the release), with install and
  ClawHub disabled;
- model providers pointed at the relay URLs;
- memory files (`MEMORY.md`, `memory/YYYY-MM-DD.md`) mapped into the agent's subtree of the
  client memory repo through `memory_write`. OpenClaw's own memory writes are redirected to a
  scratch dir and folded into memory by the supervisor through the same checks.

**Behaviour.**
- A task is a Gateway session keyed `task:<task_id>`.
- `start_task`, `send_message` and events use the Gateway's WebSocket control protocol. Method
  names are pinned in the adapter's compat table per OpenClaw version, and the adapter refuses
  versions it has not mapped.
- `send_message` is `Native`.

**Health.** All of these must hold, or the adapter is unhealthy and the instance refuses tasks
for this runtime:
- `/healthz` and `/readyz` respond;
- `openclaw security audit --json` reports no critical or high findings;
- `openclaw sandbox explain` shows the sandbox is on.

### 6.8 `openhands` adapter

Requires a target with rootless Docker (Hetzner, Proxmox, or Kubernetes in `vm` mode — KubeVirt; not a
gVisor `sandbox` pod, PS §3.8; Ever Ops requests `machine.isolation: "vm"` for these releases).

- **Server.** An OpenHands **agent-server** container (pinned image digest from the base image),
  run under rootless Docker, publishing to `127.0.0.1:3000`.
- **Tasks.** A task is a conversation. The adapter creates it via REST with the brief, the
  workspace mount `/srv/work/<task_id>`, the MCP config, and the LLM base URL set to the relay's
  host-loopback address as seen from rootless Docker, port 8787. Events come from the
  conversation event stream.
- **Messages.** `send_message` posts to the conversation (`Native`).
- **Policy.** **Confirmation mode** is on. The adapter answers each confirmation request with the
  same policy engine as the Claude Code PreToolUse hook (`pre_tool_policy = true`).
- **Sandbox.** One sandbox container per conversation.
- **Skills.** Mounted as knowledge/skill files in the agent-server's skills directory (path pinned
  in the compat table).

### 6.9 Capability matrix

| Capability | claude-code (cli) | claude-code (sdk) | codex | openclaw | openhands | ever-zero (reserved, §6.10) |
|---|---|---|---|---|---|---|
| Streaming events | ✔ stream-json | ✔ | ✔ `--json` | ✔ WS | ✔ WS | per its adapter |
| Mid-run messages | at turn boundary | at turn boundary | resume only | native | native | per its adapter |
| Resume a session | ✔ `--resume` | ✔ | ✔ `exec resume` | ✔ session key | ✔ conversation id | required |
| Pre-tool policy (block before run) | ✔ hooks | ✔ `canUseTool` | ✘ (egress + git layers) | ✔ tool deny lists + sandbox | ✔ confirmation mode | required (`hook.sock`) |
| MCP | ✔ strict config | ✔ | ✔ | ✔ | ✔ | required (`ever` server) |
| Native agentskills | ✔ | ✔ | version-dependent | ✔ | partial (knowledge files) | per its adapter |
| Sandbox | VM user `agent` | VM user `agent` | Codex workspace-write + VM user | rootless Docker | rootless Docker per conversation | VM user `agent` at least |
| Interactive take-over | ✔ `claude --resume` in tmux | ✔ (via CLI) | ✔ `codex resume` in tmux | view only (WebChat on loopback via tunnel) | view only (agent-server UI via tunnel) | per its adapter |
| Usage reporting | relay + runtime | relay + runtime | relay + runtime | relay | relay | relay |
| Providers callable | anthropic | anthropic | openai | anthropic, openai | anthropic, openai | declared by its adapter |
| Target modes (PS §3.8) | all, incl. gVisor `sandbox` pods | all, incl. gVisor `sandbox` pods | all, incl. gVisor `sandbox` pods | VM backends or Kubernetes `vm` (KubeVirt) only (rootless Docker) | VM backends or Kubernetes `vm` (KubeVirt) only (rootless Docker) | to be declared |
| Automated instances, all gate modes (§7.4) | ✔ | ✔ | ✔ (no pre-tool hook: gated kinds are caught at `request_action` and by the gateway) | ✔ | ✔ | ✔ |
| Evals (§13.3) | full suite per release | full suite per release | full suite per release | full suite per release + `openclaw security audit` | full suite per release | full suite before first selection |
| Allowed on client work | ✔ | ✔ | ✔ | ✔ under §6.7's constraints | ✔ | ✘ until its adapter ships (§6.10) |

### 6.10 `ever-zero` adapter (reserved)

Ever Zero agents join when they are ready; the slot is reserved now so nothing else has to change then:
- `RuntimeKind::EverZero`, kebab-case `ever-zero`, selectable in `agent.toml [runtime]` once the agent
  repository's validator accepts it;
- it implements the same `RuntimeAdapter` trait (§6.1), calls models only through the local relay
  (§4.4; its adapter declares the Anthropic or OpenAI surface it uses), uses the `ever` MCP server (§6.6)
  as its only way out, and runs as uid `agent` under the same unit, egress, environment-scrub and
  session rules;
- its §6.9 column is filled from its compat table when it ships; until then `start_task` returns
  `Unsupported("ever-zero")` and the image ships no harness for it (provisioning §4.2, reserved line);
- before any release may select it, it passes the adapter tests (§13.1 golden files, §13.2 scripted
  runs), the security probes (§13.3) and the agent's eval suite on the e2e machine.

## 7. Task loop

### 7.1 Link (gateway ↔ instance)

`InstanceLink` is a trait with `connect()`, `send(UpFrame)`, `recv() -> DownFrame` and
`ack(ids)`, so a Fleet-link transport can be added later. Implementation v1:

- **Connection.** `wss://instance-api…/v1/instance/link` (Ever Ops, `tag:runtime-api`), mTLS, subprotocol `ever-instance.v1`,
  WebSocket ping every 20 s.
- **Handshake.** The client sends `hello`
  `{instance_id, boot_id, agent_version, release, state, outbox_head_seq, last_down_id, t0}`. The
  server answers `welcome`
  `{server_ts, t1, resume_down_from, ack_up_to_seq, config_version, pending_commands}`.
- **Clock offset.** Computed NTP-style from `t0`, `server_ts` and the local receive time (§9.3).
- **Downstream.** Server-side it is the Valkey stream `inst:{id}:down`, consumer group `ia`. Each
  entry becomes a frame. The instance acks with `ack {ids}` → `XACK`. Unacked entries are
  redelivered after reconnect (`XAUTOCLAIM`, idle 60 s). Consumers must be idempotent by frame
  `id`; the supervisor stores handled ids for 7 days.
- **Upstream durable frames** (`task.state`, `action.request`, `question`,
  `diary.upsert`, `usage.batch`, `alert`, `session.event`, `command.result`). Each is written to the local SQLite
  outbox with a monotonic `seq` before it is sent. The server persists it, then replies
  `uack {up_to_seq}`. Non-durable frames: `health`, `task.progress` (coalesced) and `pong`.

Frame envelope (JSON text frames, ≤ 1 MiB; anything larger goes through an upload URL):

```json
{ "v": 1, "id": "01JBXA4…", "seq": 18421, "type": "task.assign", "ts": "2026-10-23T10:15:00.123Z", "payload": { } }
```

| Direction | Type | Payload (key fields) |
|---|---|---|
| down | `task.assign` | `task_id, engagement_id, priority (urgent\|normal\|low), class, title, body, source {kind, ref, url, thread_id}, repos [{full_name, default_branch}], branch_hint, definition_of_done, deadline?, attachments [{name, url, sha256}], thread [{actor {kind, display}, ts, text}]` |
| down | `task.message` | `task_id, thread_id, actor {kind: client\|operator, id, display}, text, ts` |
| down | `task.cancel` | `task_id, reason` |
| down | `action.result` | `action_id, task_id, status (executed\|approved\|rejected\|edited\|failed), note?, result?` |
| down | `instance.command` | `command: pause\|resume\|drain\|upgrade_release\|upgrade_agent\|rotate\|restart_task\|resume_task\|complete_task\|fail_task\|log_level\|collect_diagnostics\|screenshot\|export_workspace\|restore_workspace`, `args`, `issued_by`, `nonce` |
| down | `config.update` | `config_version, egress_allow, budget_overrides, allowed_models, toolchains, managed, gate_mode, gate {trusted_action_kinds, production_deploy_approved, deploy_envs, deploy_consents, waiver_ref}, retention_days` (signed; gate changes apply at the next task boundary, §7.4; a change of `egress_allow` is mirrored by Ever Ops to Ever One's `PUT /v1/machines/{id}/egress`, PS §2A.3) |
| up | `task.state` | `task_id, from, to, reason, ts, mono_ms, run_id?` |
| up | `task.progress` | `task_id, text?, files_changed, commits, turn` |
| up | `action.request` | `action_id, task_id, kind (the agent repository's action vocabulary), mode (execute\|approve), approver (operator\|buyer, when mode = approve), managed, gate_mode (buyer_approves\|provider_decides\|no_gate: the engagement's; on an operated instance the operator gate applies whatever it says), auto_decision? (trusted_action_kind\|no_gate\|deploy_consent, when mode = execute for a gated kind), waiver_ref?, consent_ref?, target, payload, reason, policy_class` |
| up | `question` | `task_id, to (client\|operator), text, severity` |
| (HTTP) | meter events | not a link frame: `POST /v1/instance/meter-events` (§9.1) |
| up | `diary.upsert` | `DiaryRecord` (§9.4) |
| up | `usage.batch` | `[UsageSample]` |
| up | `alert` | `code, severity, task_id?, detail` (§10.5) |
| up | `health` | §10.1 |
| up | `session.event` | §12 |
| up | `command.result` | `nonce, command, ok, result?, error? {code, detail}`: the answer of `export_workspace` and `restore_workspace` ([spec 019](../../019-export-before-destroy/spec.md)) |

### 7.2 Task state machine

States: `queued → briefing → working → waiting_client | waiting_operator → review → done | failed`,
plus the terminal `cancelled`. **Only `working` is billable.**

| From | To | Trigger | Actor |
|---|---|---|---|
| — | `queued` | `task.assign` received and persisted | gateway |
| `queued` | `briefing` | a slot is free (`working` + `briefing` count < `max_parallel_tasks`) and the instance is `ready`/`working`/`waiting` | supervisor |
| `briefing` | `working` | worktree ready (`git fetch` + `git worktree add` on `branch_hint`), brief rendered, `start_task` returned, first `TurnStarted` | supervisor |
| `briefing` | `failed` | setup failed 3 times (clone, toolchain, render) or briefing exceeds 10 min | supervisor → needs-a-look |
| `working` | `waiting_client` | `ask_client` called and the turn ended (run stopped at turn boundary, session kept) | runtime via `ever` |
| `working` | `waiting_operator` | any of: `ask_operator` with `blocking`; `budget.100` with `on_exhausted = pause_task`; stalled (no adapter event for `idle_timeout_minutes`); `max_task_minutes` reached; retries exhausted or loop detected; operator take-over; link offline > 30 min; release yanked | supervisor |
| `waiting_client` | `working` | `task.message` from the client on the task thread → `start_task` with resume + the message | gateway → supervisor |
| `waiting_operator` | `working` | `instance.command resume_task` (with optional note), or `action.result approved/rejected` on the blocking item | operator, or the approver of §7.4 |
| `working` | `review` | `task_done` called while gated items are pending (e.g. `pr.ready` queued) or with `outcome = needs_review` | runtime |
| `working` | `done` | `task_done{completed}` with no pending gated items | runtime |
| `review` | `done` | every pending gated action resolved as `executed`/`approved`, or `complete_task` | operator, or the approver of §7.4 |
| `review` | `working` | an action `rejected` or `edited` with feedback → feedback sent as `RunMessage::Operator{Feedback}` and the run resumed | operator, or the approver of §7.4 |
| any non-terminal | `cancelled` | `task.cancel` | gateway / operator |
| any non-terminal | `failed` | `fail_task`, or an unrecoverable adapter error with no session to resume | operator / supervisor |

On every transition the supervisor:
- persists `task.state` to the outbox;
- updates the instance activity state (§8);
- emits meter events (§9.2);
- appends to the diary.

Leaving `working` stops the run at a turn boundary (grace 120 s), except for `waiting_client` /
`review` reached through the agent's own tool call, where the run has already ended its turn.

### 7.3 Concurrency, retries, timeouts, idle detection

- **Slots.** `max_parallel_tasks` slots. The queue is ordered by priority (`urgent` > `normal` >
  `low`), then `created_at`. Operator briefs default to `urgent`. One task never runs two
  attempts at once.
- **Isolation.** Each task gets its own worktree, `/srv/work/<task_id>/<owner>__<repo>`, made from
  the mirror in `/srv/workspace`. Worktrees of finished tasks are removed with
  `git worktree remove` 24 h after `done`/`cancelled`, and kept 7 days after `failed`. These are
  our own scratch copies; the work lives in pushed branches.
- **Retries.** An adapter `Exited` without `task_done` / `ask_*`, or an `Error{retryable}`,
  triggers a retry with `resume` when a session ref exists. Backoff is 30 s, then 120 s, up to
  `max_retries`.
- **Loop detection.** Each failure gets a fingerprint (hash of error kind, exit code and the
  normalized last error line). The same fingerprint 3 times in a row → `waiting_operator` with
  reason `loop_detected`.

| Timer | Default | On expiry |
|---|---|---|
| briefing | 10 min | `failed` (reason `briefing_timeout`) |
| idle while `working` | `policy.idle_timeout_minutes` (5) | stop at turn boundary → `waiting_operator` (`stalled`); the meter transition is **back-dated** to max(last activity, last heartbeat) (§9.2) |
| stuck while `working` | `policy.stuck_after_minutes` (30) without commit, file change or progress message | alert `task.stuck` (needs-a-look), state unchanged |
| task working time | `policy.max_task_minutes` (240) of accumulated `working` | `waiting_operator` (`time_cap`) |
| `waiting_client` | none | reminder needs-a-look after 1 business day; the operator decides |
| `review` / approvals | none | SLA reminders per tier, raised by Ever Ops, not the VM |
| run stop grace | 120 s | `Interrupt`, then after 10 s `Kill` (process group) |

**Budget.** At `budget.100`:
- `on_exhausted = pause_task`: every `working` task goes to `waiting_operator` (`budget_exhausted`).
- `on_exhausted = downgrade_class`: the relay routes `code`, `plan` and `review` to the `cheap`
  model until the hour ends, and raises the alert.

The working minutes of that hour still count against the engagement's hours (Ever Ops metering); the
model cost above the budget is the provider's at-cost usage (IG §4.4). New tasks stay `queued` until the
next clock hour or a `resume_task` with `budget_override` (from the operator, or for an automated
instance from the approver Ever Ops routes it to, §7.4, IG §4.5).

### 7.4 Operated and automated instances; gate modes

`managed` (`true` = a human-operated agent, `false` = an automated agent), the engagement's
`gate_mode` and the `[gate]` table (§2.3: `trusted_action_kinds`, `production_deploy_approved`,
`deploy_envs`, `deploy_consents`, `waiver_ref`) arrive in the signed enrollment response (§3.3) and in
`config.update` (§7.1); a change applies at the next task boundary. The controller sends
`provider_decides` or `no_gate` only with the engagement's recorded waiver acceptance
(`[gate].waiver_ref`); without a `waiver_ref` the runtime treats either as `buyer_approves`. A
`deploy_consents` entry counts only on an automated instance under `no_gate`. On an operated
instance the gate mode is ignored: the operator gate holds in every mode.

Action kinds are exactly the agent repository's action vocabulary
(`message.*`, `comment.*`, `issue.*`, `branch.*`, `pr.draft`, `pr.ready`, `pr.review`, `pr.merge`,
`deploy.preview`, `deploy.production`, `secret.*`, `repo.*`, …); an unknown kind is refused.

**Classification.** Every `request_action` (§6.6) and every pre-tool verdict (§6.4, §6.7, §6.8) is
classified in this order:

1. **Forbidden** — the release's `[policy].forbidden` plus the platform floor; a
   `deploy.preview` or `deploy.production` to an environment that is not in `[gate].deploy_envs`; and a
   `deploy.production` while `production_deploy_approved = false`: refused locally in every mode
   (`policy.forbidden_attempt`).
2. **Production deploys** — `deploy.production` to an enabled environment:

   | Instance and mode | What the runtime emits |
   |---|---|
   | **automated, `no_gate`**, with a `deploy_consents` entry for that environment | `action.request{mode:"execute", auto_decision:"deploy_consent", consent_ref}`; logged in the diary and audit; nothing waits |
   | every other case — automated under `buyer_approves`, `provider_decides`, or `no_gate` without a consent for that environment; any operated instance | `action.request{mode:"approve", approver:"buyer"}`; the task waits. On an operated instance the operator reviews it first and Ever Ops then asks the client owner |

   `deploy.production` is never in `auto_approved` or `trusted_action_kinds`. The runtime never holds
   deploy credentials: the connector gateway executes an approved deploy with scoped, short-lived
   credentials and audits it.
3. **Merges** — `pr.merge` (when the release does not forbid it): always
   `action.request{mode:"approve", approver:"buyer"}` in **every** mode, `no_gate` included; never
   trusted, never covered by a standing consent; on an operated instance the operator reviews it first.
   The client approves each merge.
4. **Gated kinds** — the release's `[policy].outbound_requires_approval` (including `deploy.preview` to an
   enabled environment) plus the irreversible floor (delete, spend, external messages) — per mode:

| Gated kind on… | What the runtime emits | Approver named in the request |
|---|---|---|
| an **operated** instance (any mode) | `action.request{mode:"approve"}`; the task waits | `operator` (the console) |
| an automated instance, **`buyer_approves`** (default) | `action.request{mode:"approve"}`; the task waits | `buyer` (Ever Ops routes it to the client owner in the customer app) |
| an automated instance, **`provider_decides`** | kinds in `[gate].trusted_action_kinds` → `action.request{mode:"execute", auto_decision:"trusted_action_kind"}` with `gate_mode` and `waiver_ref` (logged in the diary and audit); every other gated kind → `mode:"approve"`, the task waits. `trusted_action_kinds` can never hold `deploy.preview`, `deploy.production` or `pr.merge` (the runtime ignores such an entry and raises `policy.config_invalid`) | `buyer` for the untrusted kinds |
| an automated instance, **`no_gate`** | `action.request{mode:"execute", auto_decision:"no_gate"}` with `waiver_ref`; **logged only** (diary entry and audit event per action); nothing waits | none |

5. **`auto_approved`** kinds execute in every mode.

Ever Ops' connector gateway applies the same classification again before it executes anything
(defence in depth), so a tampered runtime cannot widen its own gate.

**Other behaviour.** Ever Ops decides the routing; the runtime only emits the same frames:

| Behaviour | operated (`managed = true`) | automated (`managed = false`) |
|---|---|---|
| `ask_operator` | needs-a-look for the assigned operator | the same `question{to:"operator"}` frame; Ever Ops routes it to the provider's escalation contact, or the buyer if the provider set none (Q-NEW-I14); the task waits in `waiting_operator` as usual |
| Idle, stuck, loop, time cap, link loss (§7.3, §9.3) | timers, alerts and meter reasons as specified; Ever Ops notifies the operator | **the same timers, alerts and meter reasons**; Ever Ops notifies the provider's escalation contact; a task waiting on a human is never resumed automatically |
| Budget (§4.4, §7.3) | the inference gateway's budgets and caps | **identical** (IG §4.5); the controller registers `on_exhausted = pause_task` by default |
| Operator sessions (§12) | `view` / `drive` / `takeover` by the assigned operator | **none expected**: an operator attach is refused (`session.event{type:"refused", reason:"unmanaged"}`, wire value kept) unless the controller sends an incident override; break-glass `ever-ops` for `group:sec-admins` is unchanged and recorded |
| Kickoff brief, diary, meter, health | as specified | unchanged (`operator_notes` stay empty unless the provider annotates); the diary shows the gate mode |

An automated instance is never "trusted" by default, and no gate mode relaxes egress, git policy,
forbidden kinds, environment scrubbing or recording.

## 8. Instance state machine

States: `requested`, `provisioning`, `enrolling`, `ready`, `working`, `waiting`, `paused`,
`suspended`, `archiving`, `destroyed`, `failed`.

**Who holds authority.**
- **Ever Ops** owns the lifecycle states: `requested`, `provisioning`, `enrolling`, `paused`,
  `suspended`, `archiving`, `destroyed` and `failed`. It learns the machine's side (running, stopped,
  hibernated, deleted) from Ever One's events (PS §2A.4); Ever One never sets an instance
  state.
- The **instance agent** owns the activity states: `ready`, `working` and `waiting`. It derives
  them from its tasks: `working` if any task is `working`; else `waiting` if any task is
  `briefing`, `waiting_*` or `review`; else `ready`. It reports them through meter events.
- `briefing` keeps the instance in `waiting`, which is not billable. Briefing does no model work.

| From | To | Trigger | Who may trigger | Timeout | Event emitted |
|---|---|---|---|---|---|
| — | `requested` | engagement adds an instance (an Ever Now purchase imported by Ever Ops, a direct Ever Ops engagement, Ever Works enable, a team purchase adding n members, an approved trial, staff); automated agents start at once, operated agents' trials and hires at the operator's scheduled slot | client (via an Ever Now purchase or an approved trial), provider, staff, integrations | — | `instance.requested` |
| `requested` | `provisioning` | Ever Ops' worker claims `instance.provision` (engagement active, quota OK) and calls `POST /v1/machines` (or `/v1/batches` for a team) | Ever Ops worker | 30 min in `requested` → needs-a-look | `instance.provisioning` |
| `provisioning` | `enrolling` | `machine.running`, then the token consumed and `:issue-identity` done (PS §5.4) | Ever Ops worker | 10 min → `failed` (`provision_timeout`) | `instance.enrolling` |
| `enrolling` | `ready` | instance agent reports `instance.ready` (enrolled, release installed, smoke eval passed) | instance agent | 20 min → `failed` (`enroll_timeout` / `smoke_failed`) | `instance.ready` |
| `ready` | `working` | a task enters `working` | instance agent | — | meter `ready→working` |
| `working` | `waiting` | no task `working`, at least one active | instance agent | — | meter `working→waiting` |
| `working` | `ready` | no active tasks | instance agent | — | meter `working→ready` |
| `waiting` | `working` / `ready` | as above | instance agent | — | meter |
| `ready`/`working`/`waiting` | `paused` | `pause` command; the instance agent drains (stops runs at turn boundary ≤ 120 s, flushes the outbox, acks `paused_ack`); then Ever Ops calls `:stop` and Ever One powers the VM off | client (portal), operator, staff, yank of the release | drain 150 s, then forced | meter `*→paused`, `instance.paused` |
| `paused` | `ready` / `waiting` | `resume`: Ever Ops calls `:start` (or `:resume` after hibernation), Ever One powers on, the link reconnects, the instance agent reports its derived state | client, operator, staff | 10 min → `failed` (`resume_timeout`) | `instance.resumed` + meter |
| `ready`/`working`/`waiting`/`paused` | `suspended` | hours balance at 0 (no hours left from Ever Now purchases) → same drain + power-off; client notified | Ever Ops metering worker (automatic), staff | as pause | `instance.suspended` |
| `suspended` | `ready` / `waiting` | hours bought on Ever Now (imported by Ever Ops), or a suspension override by the provider's admin or lead operator → resume flow | Ever Ops metering worker, provider, staff | 10 min → `failed` | `instance.resumed` |
| `ready`…`suspended` | `archiving` | engagement ended (offboarding) | staff, client (end engagement) | — | `instance.archiving` |
| `archiving` | `destroyed` | export done; memory repo frozen; final diary flushed; the verified encrypted data export (never a VM snapshot; PS §7.6–§7.8) kept for the engagement's retention window (`retention_days`, 7–180, default 30); retention expired | Ever Ops' retention job (`:destroy`, `:wipe`) and Ever One | — | `instance.destroyed` |
| any (not `destroyed`) | `failed` | timeouts above; health silent > 15 min while the provider says the VM is running; exit 78; revoke; release install failed with no previous release | platform (automatic), staff | — | `instance.failed` + needs-a-look |
| `failed` | `enrolling` | `reenroll` (same VM, new token) | staff / operator | 20 min | `instance.enrolling` |
| `failed` | `provisioning` | `rebuild` (new VM; workspace re-cloned; memory comes from the memory repo; old VM kept until the operator confirms) | staff / operator | as provisioning | `instance.provisioning` |

**What happens inside `archiving` and `destroyed`.** The archiving step makes the encrypted data export
(PS §7.6–§7.8; no VM or volume snapshot is ever the archive) with the engagement's
`retention_days` (7–180, default 30; a per-engagement client setting); the destroying step deletes
the machine and its data volume **only once that export is verified**, the Tailscale device and the
OpenBao role, revokes the certificates and writes the destroy audit record; when `retention_until`
passes (and no legal hold is set), the wipe crypto-shreds the keys and deletes the export — all executed
by Ever One on Ever Ops' `:destroy` / `:wipe` calls (PS §2A.3). Ever One verifies every export in full
before it counts (PS §7.6 E3), refuses a prod archive destroy without two `approval_refs` from two
people, and **enforces the retention itself**: it wipes at `retention_until` + 7 days even if Ever Ops'
timer never fires, unless a legal hold is set (PS §7.8). Agent machines are product cattle: these
steps run only as the **retention job** (Ever Ops' `instance.timers`, PS §7.1, and Ever One's
`exports.retention`), never per-change by hand; meter and ledger records are kept per statute. The same export-first rule applies to
the hibernation after 72 h paused (PS §7.4 H0–H1); on Kubernetes, hibernation is a stop and destroys
nothing. Agents and operators never delete by hand.

Every lifecycle transition is an `audit_events` row and a transactional outbox event in Ever Ops
(Ever One audits its own machine operations). Instance-side transitions are meter events.

## 9. Metering and the work diary

### 9.1 Meter event schema

The wire type (`ever-tech.meter.v1`) is part of the Runtime API contract
and lives in `crates/contracts/instance-proto`; its fields and reason enum are agreed with Ever Ops'
**metering and billing**, which owns ingestion, validation, clock anchoring and the fold. The
instance agent emits exactly this type, shared with Ever Ops' implementation so the two cannot drift:

```rust
#[derive(serde::Serialize, serde::Deserialize)]
pub struct MeterEvent {
    pub schema: MeterSchema,         // const "ever-tech.meter.v1"
    pub event_id: Ulid,              // generated on the VM; the idempotency key
    pub instance_id: InstanceId,
    pub boot_id: Uuid,               // new on EVERY start of the instance agent process (not the kernel boot id)
    pub seq: u64,                    // 1, 2, 3 … per boot_id; never reused
    pub kind: MeterKind,             // state_change | heartbeat
    pub state: InstanceState,        // state AFTER the event (for heartbeats: the current state)
    pub prev_state: Option<InstanceState>, // required for state_change
    pub reason: Option<MeterReason>, // Ever Ops' meter reason enum; required into waiting|paused|suspended|failed
    pub task_id: Option<TaskId>,     // required when state = working
    pub occurred_at: OffsetDateTime, // VM wall clock, diagnostic only
    pub mono_ms: u64,                // ms since this process started (CLOCK_MONOTONIC); authoritative for durations
    pub release: String,             // juno-caldris@1.4.0
    pub runtime: RuntimeKind,
}
```

**Transport.** `POST {api_url}/v1/instance/meter-events` with `{"events": [...]}`, at most 500
events and 512 KB per request. Meter events do **not** travel as link frames, so billing evidence
does not depend on the WebSocket. The response's `acked[boot_id]` tells the agent what it may
delete from its spool.

**Task reasons → meter reasons:**

| Task-level cause (§7.2) | Instance `state` | `reason` |
|---|---|---|
| a task enters `working` (new) / resumes | working | `task_started` / `task_resumed` |
| last working task done/cancelled, none active | ready | `task_done` |
| `ask_client`, or a PR awaits the client's review/merge | waiting | `client_reply` / `client_review` / `client_merge` |
| `ask_operator`, `review`, stalled, time cap, loop detected, link lost | waiting | `operator_review` |
| an approval-required action blocks the task | waiting | `approval_pending` |
| operator take-over (§12) | waiting | `operator_takeover` |
| harness idle on an external check (CI) > 120 s | waiting | `ci_wait` |
| inference gateway 5xx/429 for ≥ 60 s | waiting | `provider_outage` / `rate_limited` |
| `budget.100` | waiting | `budget_stop` |
| pause / suspend drains | paused / suspended | `client_pause` / `operator_pause` / the billing reason in the command |
| release upgrade, smoke eval, recovery | ready | `upgrade` / `smoke_eval` / `recovery` |

`stalled`, `time_cap`, `loop_detected` and `link_lost` are kept in the task state and the diary.
They all map to `operator_review` on the meter.

### 9.2 Emission rules

1. **Every activity transition** emits one `state_change`, written to the spool in the same
   SQLite transaction as the state change.
2. **Heartbeats.** While `working`, a `heartbeat` goes out every 60 s **if the run was active in
   that window**. Active means at least one adapter event, or a tool call in flight (a build or
   test command that is still running counts). A silent window skips the heartbeat. A crash
   therefore stops heartbeats, and the fold closes the interval at the last one
   (`heartbeat_lost`).
3. **Stalls are back-dated, monotonically.** On a stall (§7.3), the `state_change` out of
   `working` carries `mono_ms = max(last activity, last emitted heartbeat)`, with the matching
   `occurred_at`. Ever Ops' meter ingestion rejects a non-monotonic `mono_ms` within a boot, so the event
   can never be earlier than the last heartbeat. Rule 2 keeps that heartbeat within 60 s of the
   last activity, so at most 60 s of idle time is billed per stall, never the whole idle timeout.
4. **Process start and stop.** On start (new `boot_id`), the first event is a `state_change` to
   the derived state with `reason = recovery`. On a clean stop, the last event is a
   `state_change` out of `working` if needed. Pause emits its event before the drain completes.
5. **Hour boundaries** need no event; the fold splits intervals.
6. **Rounding.** The instance agent never rounds. Ever Ops' worker rounds rollups to 6-minute
   increments.

### 9.3 Idempotency, clock skew, offline buffering and replay

- **Idempotency.** The server dedupes on `event_id` and on (`instance_id`, `boot_id`, `seq`).
  The agent never re-mints an `event_id` on replay: ids are written to the
  spool when the event is created.
- **Clock skew.** Billing does not depend on the VM clock: Ever Ops anchors each boot from
  `received_at − mono_ms`. Locally, chrony runs against the provider's NTP,
  and the link measures the offset on every `welcome` and every 10 min with a `ping` carrying
  `t0`. The offset is used for diary hour buckets and for these guards:
  - |offset| > 2 s → alert `clock.skew` (warning).
  - |offset| > 60 s → the supervisor **refuses to start new `working` periods** (tasks stay
    `queued`, reason `clock_unsynced`) until chrony resyncs. Running tasks continue, since
    durations come from `mono_ms`.
- **Offline buffering.** Meter events wait in the SQLite table
  `meter_spool (boot_id, seq, event_id, payload, created_at)`, separate from the link `outbox`
  that holds the other durable frames.
  - Limits: 100 000 events and 7 days, matching the ingestion side's `SPOOL_MAX_AGE`.
  - When the spool is full, the **oldest heartbeats are dropped first**. Transitions are never
    dropped. A dropped heartbeat becomes a seq gap, which the fold treats as a missed heartbeat;
    that errs on the client's side (time is not billed).
  - Diary and usage records are coalesced per hour rather than dropped.
  - The alert `outbox.pressure` is raised at 50 % full.
- **Replay.** On reconnect, the agent posts spooled meter events in (`boot_id`, `seq`) order, in
  batches of 500, one request at a time. It deletes up to `acked[boot_id]` after each response
  and backs off 1–60 s on `429`. Rejected events are logged locally and counted in the next
  health frame (`rejected_count`); they are never retried. The link outbox replays separately
  from `ack_up_to_seq + 1`.
- **Offline behaviour.** No new tasks start. Running tasks continue for up to
  `offline_pause_after_minutes` (30), then go `waiting_operator` (`link_lost`), so no unsupervised,
  unreported work piles up. The meter keeps recording throughout.

### 9.4 Work diary record

The instance agent builds one record per (instance, clock hour), keeps it in SQLite, and upserts
it upstream (`diary.upsert`) every 5 min, at every task transition and at the end of the hour. The
server keeps the highest `revision`.

```json
{
  "diary_id": "dia_01JBXC…",
  "instance_id": "0192f4a0-7c3e-7d2a-9b1e-3c5d8e2f4a61",
  "hour_start": "2026-10-23T10:00:00Z",
  "revision": 7,
  "final": false,
  "release": "juno-caldris@1.4.0",
  "working_seconds": 2840,
  "waiting_seconds": 610,
  "tasks": [
    { "task_id": "tsk_01JBXA9…", "title": "Projects API: list endpoint", "source": { "kind": "linear", "ref": "ENG-123", "url": "https://linear.app/acme/issue/ENG-123" },
      "state_at_end": "review", "working_seconds": 2840 }
  ],
  "commits": [
    { "repo": "acme/web", "branch": "juno-caldris/eng-123-projects-api", "sha": "4be1c2d", "subject": "feat(api): paginated projects list",
      "files_changed": 4, "insertions": 132, "deletions": 3 }
  ],
  "prs": [ { "repo": "acme/web", "number": 481, "url": "https://github.com/acme/web/pull/481", "state": "draft", "action": "opened" } ],
  "actions": { "executed": 3, "queued": 1, "refused": 0, "by_kind": { "pr.draft": 1, "message.progress": 2, "pr.ready": 1 } },
  "messages": { "in": 4, "out": 3, "by_channel": { "slack": { "in": 3, "out": 2 }, "linear": { "in": 1, "out": 1 } } },
  "files_touched": { "count": 6, "by_ext": { "php": 4, "md": 1, "json": 1 } },
  "summary": "Implemented the paginated projects endpoint with a feature test and opened draft PR #481 for review.",
  "operator_notes": [],
  "screenshots": [ { "ref": "s3://ever-ops-diary/ins_…/2026-10-23T10/term-01.png.enc", "ts": "2026-10-23T10:41:12Z", "kind": "terminal", "redacted": true } ],
  "tokens_internal": [
    { "model": "anthropic/claude-sonnet-5-5", "input": 412000, "output": 61000, "cache_read": 6900000, "cache_write": 380000, "cost_usd_micros": 4210000 },
    { "model": "anthropic/claude-haiku-5-5", "input": 21000, "output": 3000, "cache_read": 0, "cache_write": 0, "cost_usd_micros": 3600 }
  ]
}
```

How the fields are produced:
- `summary` is generated at hour end with the `cheap` class from `diary-summary.md.j2`, using the
  record minus `tokens_internal`. The operator can edit it in the console before the daily report.
- `operator_notes` is **filled server-side only**. The instance agent always sends `[]`, and the
  server merges.
- `screenshots` appear only when `data.screenshots` allows them: `on-demand` means the operator
  sends `instance.command screenshot`; `periodic` means one capture every 15 min of `working`.
  Captures are terminal frames rendered from the tmux pane, plus the Playwright page when a
  browser MCP is active. They are encrypted with Ever Ops' per-instance data key before
  upload (the diary bucket is Ever Ops', and Ever Ops names it).

### 9.5 Privacy, redaction and retention

| Rule | Applies to |
|---|---|
| **Tokens are internal.** `tokens_internal` is stripped by Ever Ops' Client API serializer (a separate DTO type with no such field, so it cannot leak through a forgotten filter) | Ever Ops customer app, daily report, exports |
| **No message bodies** in the diary: counts only. Bodies live in the client's own tools and in the gateway's message log | diary |
| **File paths are not listed.** Only counts by extension (paths can carry client-confidential names); the operator sees paths in the instance view | diary |
| **Commit subjects and PR titles** pass the redaction pipeline: secret patterns → `[REDACTED]`, plus e-mail and phone patterns when `data.pii_expected = true` | diary, journal |
| **Screenshots** are blurred over regions matching secret patterns in the terminal text layer before encryption; not taken for `client-confidential` unless `on-demand` and approved by the operator | screenshots |
| **Transcripts** (full runtime streams) are internal only, redacted on upload, never shown to clients | transcripts |

| Data | Retention (default) | Note |
|---|---|---|
| Meter events, billable rollups | per statute, default 7 years | statutory record (meter and ledger kept per statute; Q-NEW-I2) |
| Diary records (without screenshots) | engagement + 24 months | client-visible history |
| Screenshots | 30 days | |
| Transcripts | 90 days | debugging and quality |
| Session recordings (§12) | 90 days | audit |
| On-VM copies (outbox, transcripts, recordings) | until acknowledged upstream + 7 days | removed by the instance agent's own sweeper |

## 10. Health, heartbeat, self-update, release pinning, failure modes

### 10.1 Health frame (every 30 s on the link)

```json
{ "state": "working", "tasks": { "working": 1, "waiting_client": 0, "waiting_operator": 0, "review": 1, "queued": 0 },
  "release": "juno-caldris@1.4.0", "agent_version": "0.3.1", "image": "ever-agent-base-2026.10",
  "runtime": { "kind": "claude-code", "version": "2.3.4", "ok": true },
  "load1": 1.8, "mem_used_pct": 61, "disk_free_pct": 47, "inodes_free_pct": 88,
  "clock_offset_ms": -14, "outbox_depth": 0, "cert_expires_in_h": 102, "lease_ok": true,
  "egress_denied_5m": 0, "budget_hour_used_pct": 42 }
```

`/metrics` (Prometheus text) on the machine's **tailnet address and loopback**, port 9469
(`[metrics].listen`; on `sandbox` pods loopback only, reached through userspace tailscaled, §11.7).
node-exporter (VM guests) and the agent's metrics are scraped by Ever One's vmagent over the tailnet
(`tag:monitoring` → `tag:agent-instance:9100,9469`); the ACL admits no other source. A
`sd_notify("WATCHDOG=1")` is sent every 20 s, but only while the supervisor loop is turning (on
`sandbox` pods the kubelet's liveness probe on `127.0.0.1:9469/healthz` plays that role).

**Ever Ops keeps the metric registry.** These are **all** the series the runtime emits; each also carries `managed`,
`runtime` and, from the scrape relabeling, `backend`, `isolation` (`sandbox` \| `vm`), `provider_h`,
`region`, `image_version` (PS §10.1); the scrape target identifies the machine, and no client, task or
engagement id is a label. The runtime emits **no heartbeat-age series**: heartbeat age is measured
once, by Ever Ops (`ever_ops_instance_heartbeat_age_seconds`).

| Metric | Type | Labels / meaning |
|---|---|---|
| `co_runtime_version` | gauge (info, 1) | `agent_version`, `release`, `runtime_version`, `instance_proto_version` |
| `co_runtime_state` | gauge (0/1 per state) | `state` (`ready`, `working`, `waiting`) |
| `co_runtime_tasks` | gauge | `state` (`queued`, `briefing`, `working`, `waiting_client`, `waiting_operator`, `review`) |
| `co_runtime_tasks_total` | counter | `adapter` (`claude-code`, `codex`, `openclaw`, `openhands`, `ever-zero`), `outcome` (`done`, `failed`, `cancelled`) |
| `co_runtime_adapter_healthy` | gauge (0/1) | `adapter` |
| `co_runtime_actions_total` | counter | `kind` (action vocabulary), `decision` (`executed`, `queued`, `refused`), `gate_mode`, `auto_decision` |
| `co_runtime_spool_depth` | gauge | `spool` (`meter`, `outbox`) |
| `co_runtime_link_connected` | gauge (0/1) | — |
| `co_runtime_clock_offset_seconds` | gauge | — |
| `co_runtime_cert_expiry_seconds` | gauge | — |
| `co_runtime_secret_leases_total` | counter | `source` (`secrets_edge`, `runtime_api`), `outcome` |
| `co_runtime_egress_denied_total` | counter | `layer` (`proxy`, `nftables`, `network_policy` as reported by the proxy on `sandbox` pods) |
| `co_runtime_budget_hour_used_ratio` | gauge | — |
| `co_runtime_alerts_total` | counter | `code` (§10.5), `severity` |
| `co_runtime_self_updates_total` | counter | `outcome` (`ok`, `rolled_back`) |
| `co_runtime_disk_free_ratio`, `co_runtime_mem_used_ratio`, `co_runtime_load1` | gauge | the health-frame values (§10.1 above) |

**Ever Ops side.** No health frame for 3 min → needs-a-look `instance.unresponsive`. No health
frame for 15 min while Ever One says the machine is running (`MachineView.state`, no
`machine.unhealthy`) → `failed`.

### 10.2 Release pinning

- An instance runs exactly `agent_instances.release_id` (Ever Ops' agent registry). Changing it takes
  `instance.command upgrade_release {release_id, bundle_url, bundle_sha256, signature}`.
- **Upgrade steps:**
  1. Download into `/srv/agent/releases/<slug>@<ver>/`.
  2. Verify the sha256 and the registry ed25519 signature. The public key is baked into the image
     and also delivered at enrollment.
  3. Run the agent repository's install-time checks on the bundle.
  4. Wait for a task boundary: no `working` tasks; queued tasks are held. Upgrade minutes are not
     billable.
  5. Run `install()` on the adapters and the smoke eval.
  6. Flip `current`. Keep the last two releases.
- **Failure handling.** A failed smoke eval flips back automatically and raises the alert
  `release.smoke_failed`.
- **Yank.** A `pause` command arrives with reason `release_yanked`.

### 10.3 Self-update of the binary

- **Releases.** Binaries are built by Ever One's CI in `ever-co/one` from tag
  `instance-agent-vX.Y.Z` and signed with minisign (ed25519, key in Ever One's OpenBao transit;
  public key in the image). They are published to Ever One's runtime release store; Ever Ops gets
  presigned download URLs for them.
- **Pinning.** Ever One publishes every runtime version with its rollout stage
  (`GET /v1/runtime-releases` on the Provisioner API, Q-NEW-I10). Rollout is staged: canary
  instances (internal instances and trial instances) → 10 % → 100 %, with a soak of at least
  24 h per stage, gated on the alert rate Ever One sees. Ever Ops pins a version per instance
  (`agent_instances.agent_version`) inside the stage that is open and sends the command.
- **Flow on `upgrade_agent {version, url, sha256, minisig}`:**
  1. Download to `/opt/ever-instance-agent/releases/<ver>/` and verify the sha256 and signature.
  2. Run `<new> self-test`: config parse, SQLite migration dry run on a copy, socket bind test and
     compat tables against the installed runtimes.
  3. Drain at a task boundary, exactly as for a release upgrade.
  4. Write `pending_upgrade {from, to, at}`, point `previous` at the old binary and `current` at
     the new one, and exit with code 0. systemd restarts it.
  5. The new binary must reach `welcome` on the link within 120 s and then delete
     `pending_upgrade`.
- **Rollback.** If the new binary crashes 5 times within 600 s, `OnFailure=` runs
  `ever-instance-agent-rollback.service`. It flips `current` back to `previous`, writes
  `rollback {from, to, reason}` and restarts the old binary, which reports the alert
  `agent.rollback`. On boot, a `pending_upgrade` older than 10 min without success also triggers
  the rollback.
- **Database migrations.** SQLite migrations are forward-compatible for one version: version N+1
  may add tables and columns but must not drop them. That keeps rollback safe.

### 10.4 Smoke eval on the instance

At `enrolling → ready` and after every release upgrade, the instance runs the release's `smoke`
evals in eval mode against a **local** fake action sink. It uses a temporary
workspace under `/srv/work/_smoke/` and the real inference gateway under the eval cost centre. Pass means
the instance may take tasks. Smoke minutes are not billable.

### 10.5 Failure modes and alerts

Every alert is sent as an `alert` frame to Ever Ops. Ever Ops turns it into a needs-a-look item for the
assigned operator (automated instances: the provider's escalation contact, §7.4), a Prometheus series,
and an e-mail/Slack notification to the operator channel for `high`.

| Code | Condition | Severity | Automatic action |
|---|---|---|---|
| `budget.80` | hourly cost ≥ `warn_ratio` × budget | info | none |
| `budget.100` | hourly cost ≥ budget, or the inference gateway returns `budget_exhausted` | warning | `on_exhausted` (§7.3) |
| `task.stuck` | `stuck_after_minutes` without progress | warning | none |
| `task.stalled` | idle timeout | warning | task → `waiting_operator` |
| `task.loop_detected` | same failure fingerprint 3× | warning | task → `waiting_operator` |
| `runtime.crash` | harness exited abnormally | info (warning on the 3rd within 10 min) | retry with resume; after 3 crashes in 10 min, task → `waiting_operator` |
| `runtime.unhealthy` | adapter `health()` not ok for 2 min, or compat mismatch | high | refuse new tasks for that runtime |
| `disk.low` | free < 15 % | warning | prune worktrees of finished tasks and Docker build cache (our own caches) |
| `disk.critical` | free < 5 % | high | stop intake; at < 2 %, pause running tasks at turn boundary |
| `clock.skew` | \|offset\| > 2 s (warning), > 60 s (high) | warning / high | > 60 s: no new working periods |
| `cert.expiring` | < 24 h left and renewal failing | high | none |
| `secrets.lease_failed` | OpenBao login/renew failing 10 min | high | stop intake |
| `link.offline` | no link for 5 min (raised after reconnect, from the buffer) | warning | after 30 min, tasks → `waiting_operator` |
| `outbox.pressure` | outbox > 50 % | warning | none |
| `egress.denied` | > 20 denied connections by uid `agent` in 5 min, or any denied connection to a known exfiltration category (paste sites, raw IPs) | high | diary note; the operator decides; repeated within 1 h → pause the instance |
| `policy.forbidden_attempt` | a forbidden action, git push or blocked tool requested | high | refused; needs-a-look with the transcript excerpt |
| `policy.git_violation` | server-side detection (§5.3) | critical | instance paused |
| `workspace.cleanup_failed` | the staging directories of a restore that was cut off could not be removed | high | tried again at the next start or restore (spec 019 decision 47) |
| `release.smoke_failed` | smoke eval failed after upgrade | high | automatic flip back |
| `agent.rollback` | self-update rolled back | high | none |
| `runtime.config_tampered` | rendered config hash mismatch | warning | re-render |
| `policy.config_invalid` | a signed `[gate]` that breaks a fixed rule (e.g. `deploy.production` or `pr.merge` in `trusted_action_kinds`) | high | the offending entry is ignored; the rest applies |

## 11. Security hardening on the VM

### 11.1 Network and Tailscale

The provisioning spec is the authority for the network: provider firewall with no inbound
(§3.5/§3.6), Tailscale tags and the ACL with its tests (§6.1–§6.2: `tag:agent-instance` may reach
only `tag:runtime-api:443` and `tag:gateway:443` (Ever Ops), `tag:inference-gateway:443` and
`tag:platform:443,3100` (Ever One); instances cannot reach each other, whatever their provider), and sshd masked. Duties of this binary:
- Bring the tailnet up with the enrollment auth key exactly as provisioning §5.4 says.
- On every link connect, Ever Ops checks `tailscale whois`: the source address must be the
  device registered for this instance (`MachineView.tailnet`, PS §2A.3). The binary does nothing extra for this.
- Expose `/metrics` only on the tailnet address and loopback (`:9469`, §10.1). Ever One's vmagent
  (`tag:monitoring`) scrapes it and node-exporter over the tailnet (provisioning §6.2); nothing
  scrapes the machine from outside the tailnet.

### 11.2 Egress

The three layers are specified in provisioning §6.3:
1. nftables (`inet ever_egress`, loaded by `ever-nft.service`) lets uids `agent` and `eval` reach
   loopback, the tailnet and TCP 443 only on the allowlisted address sets that `unbound` fills; the
   supervisor `ever-agent` reaches only loopback and the tailnet;
2. the `ever-egress` CONNECT proxy on `127.0.0.1:3128` enforces the same signed allowlist by host/SNI
   for every harness environment;
3. the backend's network edge: the provider firewall (Hetzner), the Proxmox security group, or the
   tenant namespace's NetworkPolicies (Kubernetes, PS §3.8).

`unbound` (`ever-dns`) resolves allowlisted zones only, and `169.254.169.254` is dropped for
every uid except root.

What this binary adds:
- **`egress` subcommand.** It *is* the `ever-egress` proxy. It verifies the allowlist signature,
  refuses to start without a valid document, and falls back to the `platform`, `os` and
  `tailscale` sets when the document expires. It logs `{ts, host, port, bytes_up, bytes_down,
  decision}`.
- **Agent-specific sets.** Ever Ops builds and signs the allowlist's agent-specific part from
  `agent.lock.json`: `[machine].egress_allow` plus the `egress` lists in `tools/mcp.toml`, and
  `browsers` when `[machine].browsers = true`. The engagement-level `client` set is approved in the
  Ever Ops customer app. The base sets (`platform`, `os`, `tailscale`, `egress-base.txt`) are Ever
  One's and ship with the image. The supervisor never edits the allowlist; it only installs the signed documents it
  receives (`config.update`).
- **Proxy for children.** Every harness environment gets `HTTPS_PROXY`/`HTTP_PROXY` set to
  `127.0.0.1:3128` and `NO_PROXY=127.0.0.1,localhost,.ts.net` (provisioning §4.4). Rootless Docker
  traffic leaves as uid `agent`, so sandbox containers are subject to the same rules; they reach
  the relay through rootless Docker's host-loopback address.
- **Deny counters.** Proxy denials and nftables drop counters feed the alert `egress.denied`
  (§10.5) and the eval `egress` assertion.
- **Install window.** Release-time installs (MCP servers, toolchains) go through the same proxy,
  with the `registries` set active.

### 11.3 Users and groups

The users and uids are those of provisioning §4.4. This spec adds two:

| User | Purpose | Notes |
|---|---|---|
| `ever-agent` (990) | the supervisor | no login, no sudo; may start/stop only `ever-harness@*.service` (polkit) |
| `ever-egress` (991) | `ever-instance-agent egress` | no login |
| `agent` (1000) | every runtime process, MCP servers, git, tests (inside `ever-harness@`) | no sudo; member of `agentsock` (socket access); rootless Docker under this user. **Never in the `docker` group**, which would be root-equivalent |
| `operator` | operator login via Tailscale SSH or Ever Ops' session broker (operated instances only, §7.4, §12) | no general sudo; exactly one sudoers rule, `/etc/sudoers.d/operator`: `operator ALL=(ever-agent) APPARMOR_PROFILE=ever-instance-agent NOPASSWD: /usr/local/bin/ever-instance-agent attach *` (the helper runs as `ever-agent` under the runtime's AppArmor profile, which sudo names because the profile attaches to no path; its tmux client runs as `agent`, the server's owner, through `/etc/sudoers.d/ever-agent`); this file is what provisioning IT-09 compares |
| `ever-ops` (1001) | **break-glass** login for `group:sec-admins` via Tailscale SSH (provisioning §4.4, §6.2) | full sudo (logged by auditd and the SSH recorder); member of `agentsock`, so `ever-instance-agent attach` works without sudo |
| `eval` (added here) | assertion runner in eval mode | can read `/srv/work`; cannot read `/home/agent` |
| `ever-install` (added here) | release install (npm/cargo/mise fetches) | writes only `/opt/ever-mcp` and the mise data dir, only during `install()` |

### 11.4 Filesystem layout

This follows provisioning §8.1, which is the authority. Additions are marked `+`.

```
/opt/ever-instance-agent/            ever-agent 0755  releases/<ver>/, current → …, previous → … (+)
/usr/local/bin/ever-instance-agent   → /opt/ever-instance-agent/current/ever-instance-agent
/opt/ever-instance-agent/git-hooks/  root 0755        pre-push (§5.3) (+)
/opt/ever-mcp/<name>@<ver>/          ever-agent 0755  pinned MCP servers (+)
/opt/ever/                           root 0755        toolchains and runtime CLIs from the image (provisioning §4.3)
/etc/ever-instance-agent/            root 0755        trust/, egress-base.txt, runtimes.json, image-version (image);
                                                      enroll.toml (before enrollment only); config.toml (ever-agent 0640)
/etc/claude-code/                    root 0755        managed-settings.json, CLAUDE.md (rendered by enroll/install through a root oneshot) (+)
/run/ever-instance-agent/            ever-agent 0751  tls/ (0700; key.pem 0600, tmpfs, lost on reboot), sockets cred/hook/mcp
                                                      (0660 ever-agent:agentsock), control.sock (0600), runs/ (0770), tmux/ (0770 agent:agentsock)
/var/lib/ever-instance-agent/        ever-agent 0700  transcripts/, recordings/ (bind mounts of /srv/state/ia-transcripts, /srv/state/ia-recordings)
/srv/agent/releases/<slug>@<ver>/    ever-agent 0755  unpacked bundle (read-only to agent); current → …
/srv/agent/runtime/<runtime>/        ever-agent 0755  rendered configs, system.md, mcp.json (+)
/srv/state/ia/                       ever-agent 0700  state.sqlite: state, link outbox, meter spool (+)
/srv/state/ia-diary/                 ever-agent 0700  screenshots and diary items waiting for upload
/srv/workspace/<owner>/<repo>        agent 0750       mirrors
/srv/work/<task_id>/                 agent 0750       per-task worktrees (+)
/srv/memory/                         ever-agent 0755  client memory checkout (read-only to agent; writes through memory_write)
/srv/state/home-agent/ → /home/agent agent 0700       $HOME of agent: ~/.claude, ~/.codex, ~/.openclaw, rootless Docker data
/srv/state/cache/, /srv/state/tmp/   agent 0750       caches, TMPDIR
```

`/srv` is the LUKS2 data volume (provisioning §8.1–§8.2), mounted `nodev,nosuid` after the root
`unlock` oneshot opened it and before the supervisor starts (§2.4). Nothing in this spec writes client
data outside it (the tmpfs identity is not client data).

### 11.5 Environment scrubbing

Every child (runtime, MCP server, hook, git helper) gets an environment **built from scratch**,
never inherited:
- **Base allowlist:** `PATH` (fixed), `HOME`, `USER`, `LOGNAME`, `SHELL=/bin/bash`, `LANG`,
  `LC_ALL`, `TZ=UTC`, `TERM`, `COLORTERM`, `XDG_RUNTIME_DIR` (for rootless Docker),
  `DOCKER_HOST`, the `mise` shims `PATH`, `PLAYWRIGHT_BROWSERS_PATH`.
- **Adapter additions:** only keys from a static per-adapter list, e.g. `ANTHROPIC_BASE_URL`,
  `ANTHROPIC_API_KEY=ever-local`, `OPENAI_BASE_URL`, `OPENAI_API_KEY=ever-local`, `CODEX_HOME`,
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, `DISABLE_AUTOUPDATER=1`, `GIT_TERMINAL_PROMPT=0`,
  plus `GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, `GIT_COMMITTER_NAME` and `GIT_COMMITTER_EMAIL` from
  `[agent.identity]`.
- **Hard drops.** Any name matching
  `(?i)(secret|token|passw(or)?d|credential|api[_-]?key|private[_-]?key|auth|cookie|session)` is
  dropped **unless** it is on the adapter list with a known non-secret value (`ANTHROPIC_API_KEY`
  is allowed only with the exact value `ever-local`). The `EVER_IA_*` namespace and `RUST_LOG` are
  never passed.
- **MCP servers** additionally receive their `secrets` from the lease, and nothing else.
- **Fixed values.** `umask 0027`; `TMPDIR`, the proxy variables and the `DISABLE_*` switches from
  provisioning §4.4. Resource limits come from the `ever-harness@` unit (`MemoryMax=85%`,
  `TasksMax=4096`), so a runaway build cannot starve the supervisor (`MemoryMax=10%` of its own).

### 11.6 Other hardening

- **Capabilities.** The supervisor runs with an empty capability set (§2.4). Harness units run
  with `NoNewPrivileges`.
- **Patching.** `unattended-upgrades` installs security updates only, with no automatic reboot. A
  reboot is an operator-scheduled maintenance action.
- **Kernel settings:** `kernel.kptr_restrict=2`, `kernel.dmesg_restrict=1`,
  `kernel.unprivileged_bpf_disabled=1`, `kernel.yama.ptrace_scope=2`. ptrace scope 2 stops `agent`
  from attaching to the supervisor or reading its memory; `/proc/<supervisor pid>` is unreadable
  to `agent` because the supervisor runs as another uid with `hidepid=2` on `/proc`.
- **No GUI and no display.** Browsers run headless through Playwright.
- **Weekly audit.** `doctor --json` runs weekly from Ever Ops as `instance.command
  collect_diagnostics` and goes into Ever Ops' fleet view and Ever One's fleet health dashboard. For OpenClaw instances it
  includes `openclaw security audit`.

### 11.7 Sandbox profile (gVisor pods on Kubernetes, Pod Security `restricted`)

§11.1–§11.6 are the **VM profile** (Hetzner, Proxmox, KubeVirt, other clouds) and stay as written. A
`sandbox` machine (PS §3.8) is one pod with `runtimeClassName: gvisor` in a namespace enforcing Pod
Security `restricted`: no root, no capabilities, no privilege escalation, no host paths. The runtime
detects the profile from the enrollment response (`volume.encryption = csi`) and from `run --init`, and
runs as follows.

**Pod shape** (rendered by the provisioner, PS §3.8):

- one container, entrypoint `ever-instance-agent run --init`; `securityContext`: `runAsNonRoot: true`,
  `runAsUser: 990`, `runAsGroup: 990`, `fsGroup: 990`, `allowPrivilegeEscalation: false`,
  `capabilities.drop: [ALL]`, `seccompProfile: RuntimeDefault`, `readOnlyRootFilesystem: true`;
  `automountServiceAccountToken: false`; `dnsPolicy: None` with the target's upstream resolvers;
- volumes: the PVC `agv-<short10>` at `/srv` (encrypted by the CSI driver with its per-PVC key — no
  `cryptsetup`, no `volume` lease item); `emptyDir {medium: Memory}` at `/run/ever-instance-agent` (the
  identity stays on tmpfs and is lost on a pod restart → `:rejoin`); `emptyDir` at `/tmp`; the Secret
  `ag-<short10>-enroll` (the enrollment token, read-only, `defaultMode: 0400`) at
  `/etc/ever-instance-agent/enroll.toml`; the Secret `ag-<short10>-trust` (the Instance CA chain and the
  controller's signing public keys) at `/etc/ever-instance-agent/trust/`. The instance's private key is
  generated in the pod and **never** becomes a Secret;
- an init container `ag-init` (same uid, same restrictions) prepares the `/srv` layout of §11.4 on the
  PVC (directories and modes; ownership comes from `fsGroup`). Everything that needs root on a VM is done
  by the provisioner instead: the network edge (the instance's `CiliumNetworkPolicy`, PS §3.8), volume
  encryption (the CSI driver), the enrollment Secret (`deliver_enrollment`).

**Process model.** Every process runs as **one uid, `ever-agent` (990)**: the supervisor in `--init`
mode enrolls itself (no root oneshot), starts `tailscaled --tun=userspace-networking` with its state on
the PVC, the `ever-egress` CONNECT proxy, the harness processes, the MCP servers and the relay, and
reaps them. `/metrics` and the relay bind loopback only; userspace tailscaled delivers the tailnet scrape
to loopback.

**Controls of the VM profile that the sandbox profile drops, and what replaces them:**

| VM-profile control | Sandbox profile |
|---|---|
| separate uids `ever-agent`, `ever-egress`, `agent`, `eval`, `ever-install`; peer-uid checks on `cred.sock` / `hook.sock` / `mcp.sock` | **dropped**: one uid. The sockets check the caller's **pid ancestry** instead (the peer pid must descend from the run the supervisor started; the memory-repo token is never minted for a harness pid); the supervisor sets `PR_SET_DUMPABLE=0`, so same-uid `ptrace` and `/proc/<pid>/mem` reads are refused |
| root oneshots `ever-agent-enroll`, `ever-srv-unlock`, `ever-nft`, rollback; systemd units, polkit, `ever-harness@`, watchdog | **dropped**: `run --init` does enrollment and supervision; the kubelet's liveness probe replaces the watchdog; rollback = the launcher falls back to the image's baked binary after 5 crashes in 10 min (self-updates install into `/srv/agent/bin/<ver>/` because the root filesystem is read-only) |
| LUKS `/srv` opened with `cryptsetup` and the `volume` key | **dropped**: the CSI driver's per-PVC encryption (PS §3.8); crypto-shred deletes that key (PS §7.8 W3) |
| nftables `inet ever_egress`, `unbound` filling allow sets, `ufw` | **dropped in the guest**: the per-instance `CiliumNetworkPolicy` (`toFQDNs` from the same signed allowlist; DNS rules answer only allowlisted names) plus the in-pod `ever-egress` proxy for every child (`HTTPS_PROXY`); the edge, not the proxy, is the enforcing layer here, because a same-uid child could bypass the proxy |
| metadata `169.254.169.254` blocked for every uid but root | blocked for the whole pod by the network policy; the enroll step takes the server id from the pod UID (Downward API), not from a metadata service |
| auditd rules (`ever-identity`, `ever-config`, `ever-runtime`, …) | **dropped** (gVisor has no kernel audit): the runtime's own audit events (actions, git, sessions), the Kubernetes audit log for the tenant namespace and Cilium/Hubble flow logs |
| AppArmor profiles, kernel sysctls (`kptr_restrict`, `dmesg_restrict`, `unprivileged_bpf_disabled`, `ptrace_scope=2`, `hidepid=2`) | **dropped inside the guest**: gVisor's user-space kernel is the boundary and exposes no host kernel state; `runsc` itself runs under the node's seccomp and AppArmor |
| root-owned, read-only rendered configs and release (`/srv/agent/*`, `/etc/claude-code/*`) | the image's own binaries and runtimes stay immutable (`readOnlyRootFilesystem`); rendered configs on the PVC are writable by the single uid, so the tamper check of §6.3 runs at **every** `start_task` and every 5 min, and the connector gateway re-checks every action (§7.4) |
| rootless Docker | **unavailable**: OpenClaw and OpenHands run only on `vm` (§6.7, §6.8) |
| Tailscale SSH as `operator` (one sudo rule) and `ever-ops` (break-glass sudo) | sessions land as the single uid, still recorded (`enforceRecorder`); there is no root in the pod at all; break-glass beyond that is the provisioner's `:quarantine`, `:snapshot`, `:revoke` |
| node-exporter, journald, the kernel log | **dropped**: kubelet volume stats and cAdvisor for disk and memory (PS §10.1), the supervisor's JSON log on stdout collected by the agent cluster's log agent |

Everything else in this spec — enrollment and identity rotation (§3), the lease paths (§4, without
`volume`), the relay, the git helper and `gh` shim, the adapters `claude-code` and `codex`, the task
loop, gate modes, metering, the diary and recording — is unchanged on `sandbox` pods.

## 12. Operator session attach

Phase 1 uses Tailscale SSH and tmux. Phase 2 is a web terminal through the Ever Works Fleet
session daemon. **Who may attach directly:** `group:sec-admins` (as `ever-ops`) and the operators of
providers allowed direct SSH (`direct_ssh = true`, PS §6.2, Q-NEW-P15). Every other provider's
operators attach only through **Ever Ops' session broker** (`tag:session-broker`), which
opens the same Tailscale SSH session as user `operator`, runs `ever-instance-agent attach`, relays the
terminal into the Ever Ops console, and checks that the operator belongs to the instance's provider and
is assigned to it (Q-NEW-I11). Recording and audit below are identical on both paths. **Automated
instances** (`managed = false`, §7.4) have no assigned operator: no session is expected, the broker and
the binary refuse operator attach unless Ever Ops sends an incident override, and break-glass by
`group:sec-admins` stays as it is.

**tmux layout.** The supervisor runs one tmux server for uid `agent` on
`/run/ever-instance-agent/tmux/agent.sock`. Each run gets a session `run-<task short id>` with:
- window 0: `ever-instance-agent watch <run_id>`, a live, read-only rendering of the event stream
  (turns, tool calls, file changes, actions, questions);
- window 1: a `bash` shell as `agent` in the worktree, for inspection.

**Attach modes** (`ever-instance-agent attach <run_id> --mode …`, run by `operator` through its one
sudo rule, §11.3, or by `ever-ops` for break-glass):

| Mode | What happens | Instance/task state | Billing |
|---|---|---|---|
| `view` | `tmux attach -r` (read-only) | unchanged | unchanged |
| `drive` | read-write attach to window 1; the harness keeps running | unchanged | unchanged (the agent is working) |
| `takeover` | the adapter stops the run at turn boundary, keeping the session ref; window 2 opens the interactive harness resumed on the same session (`claude --resume <id>`, `codex resume <id>`), as `agent`, in the worktree | task → `waiting_operator` (reason `operator_takeover`) | **not billed as agent time**. Operator time is tracked by Ever Ops; extra human hours are agreed beforehand and bought on Ever Now at the provider's human rates (Q-NEW-I4) |
| release | operator runs `ever-instance-agent attach --release <run_id> [--note "…"]` | headless run resumes with the note as `RunMessage::Operator{Instruction}`; task → `working` | resumes |

**Recording.** With `sessions.record = true`, every attach starts `tmux pipe-pane` into an
**asciicast v2** writer inside the supervisor. Input keystrokes are not recorded, only pane output
plus timing. The recording goes to `recordings/<session_id>.cast.zst`. On detach it is redacted
(the same secret patterns as §2.5) and uploaded through a presigned URL (Ever Ops) to
`ever-ops-sessions/<provider_id>/<instance_id>/<session_id>.cast.zst` (the bucket is Ever
Ops'). Retention is 90 days.

**Audit.** `session.event` frames are mirrored into `audit_events` and shown in the client's audit
trail as "Operator <First L.> inspected the agent's session (12 min)":
- `{type:"attached", session_id, operator (Rauthy subject, Ever ID federated, from the Tailscale identity or the session broker → Ever Ops mapping), via (tailscale_ssh | session_broker), mode, run_id, ts}`
- `{type:"mode_changed", …}`
- `{type:"detached", duration_s, recording_key}`

**Phase 2: Fleet web terminal.** The VM also runs the Ever Works Fleet node, enrolled at
provisioning in Ever Ops' Ever Works account, as an outbound-only node. Fleet terminal sessions are
keyed by an Ever Works `AgentRun` id, capped at 1 hour, and attachable only by the run owner, so the
web terminal needs one Ever Works change: a terminal provider that attaches to an existing tmux target
on the node, with the viewer/driver role mapped to our modes. The recording and audit events above stay
ours. Until then, Ever Ops' operator console ("Open session") shows the operators of a provider with
direct SSH the `tailscale ssh operator@ag-<short10> -- sudo -u agent ever-instance-agent attach <run>`
command (Q-NEW-I6), and opens a session-broker terminal for every other provider's operators.

## 13. Test plan

### 13.1 Unit tests (`cargo test`, no network)

- **Task state machine:** proptest over random event sequences. Invariants: only listed
  transitions occur; `working` count ≤ slots; terminal states are absorbing; every transition
  writes exactly one outbox row.
- **Instance activity derivation:** for all task-state multisets, the derived state matches the §8
  rules.
- **Meter:** heartbeats only in active windows; back-dated `mono_ms` never below the last
  heartbeat; a new `boot_id` with `seq` restarting at 1 after a simulated process restart; every
  emitted event validates against the `ever-tech.meter.v1` fixtures shared with Ever Ops' meter
  ingestion tests; Ever Ops' fold, fed the agent's output under injected
  wall-clock jumps of ±1 h, yields the scripted working minutes.
- **Outbox:** heartbeats dropped first at capacity; transitions never dropped; replay order and
  batch acks; idempotent resend.
- **Policy classifier:** every action-vocabulary kind lands in the right list; the pre-push
  classification table (§5.3); the Claude Code deny patterns match the bypass attempts listed.
- **Env scrub:** secret-shaped names dropped; `ANTHROPIC_API_KEY` passes only with `ever-local`;
  `EVER_IA_*` is never passed.
- **Redaction:** the gitleaks rule subset on fixtures; log-layer field-name drops; asciicast
  redaction.
- **Credential helper protocol:** parsing `get`/`erase`; `password_expiry_utc` formatting; a peer
  uid that is not `agent`/`eval` → `quit=1`.
- **Relay:** model allowlist per run; usage extraction from recorded Anthropic and OpenAI SSE
  fixtures; budget threshold events.
- **Adapters:** recorded stdout/stream fixtures for each pinned runtime version map to the
  expected `AdapterEvent` sequence (golden files). The compat table rejects unknown versions.

### 13.2 Integration tests (`crates/plugins/agent-runtime/tests`, fake gateway)

The `fake_controller` module of `crates/test-utils` implements both sides the runtime talks to: Ever Ops' Runtime API (enroll, cert
renew, secret lease, github token, uploads, meter, the WebSocket link backed by an in-memory stream,
and an action sink) and Ever One's services (a fake inference gateway that replays canned
responses with usage and cost headers, a fake bao-edge, a fake `:issue-identity`). It is generated from
the same `instance-proto` types and OpenAPI documents, so a contract change breaks these tests first. The `scripted` adapter replays event
scripts in place of a real harness. Scenarios (each test asserts outbox frames, meter events and
the diary):

1. Enroll happy path (the request and response of §3.3 validate against the `instance-proto` schema);
   token reuse and expiry → `401 enrollment_refused {reason: token_invalid}`; binding mismatch →
   `{reason: binding_mismatch}` + alert; wrong image → `{reason: image_mismatch}`.
2. Assign → briefing → working → `task_done` → done, with meter transitions and heartbeats at
   60 s (tokio paused clock).
3. `request_action` for each policy class: executed / queued + `action.result` approve and reject
   → `review` → `done` / `working`.
4. `ask_client` → `waiting_client` → `task.message` → resume.
5. Idle stall → back-dated transition; stuck alert; `max_task_minutes`.
6. Crash ×3 with the same fingerprint → `loop_detected`.
7. Budget 80 % and 100 % with both `on_exhausted` modes; proxy `budget_exhausted` while the local
   counter lags.
8. Link drop for 45 min: buffering, the 30-min pause of running tasks, reconnect replay; the
   worker fold reproduces exact working minutes; duplicate delivery is ignored.
9. Clock skew of 90 s → no new working periods; resync → resumes.
10. Pause/resume drain with a run mid-turn; `suspended` path.
11. `upgrade_release`: signature failure refused; smoke failure flips back.
12. `upgrade_agent`: self-test failure aborts; a crash-looping new binary rolls back (run under a
    test systemd in a container).
13. Cert renewal at 66 %; forced `rotate`; `revoke` → link refused.
14. Git credential: allowed repo → token; a repo not in the workspace → denied; `agent` asking for
    the memory repo → denied; pre-push default branch → refused.
15. Automated instance (`managed = false`, §7.4, `buyer_approves`): an approval-required action produces
    `action.request{mode:"approve", approver:"buyer"}`; `ask_operator` produces the same `question`; an
    idle stall emits `task.stalled` and the back-dated meter transition; an operator `attach` is refused;
    a budget exhaustion pauses the task exactly as for an operated instance.
16. Per runtime: scenarios 2, 4, 7 and 10 run once per adapter fixture set (`claude-code` cli and sdk,
    `codex`, `openclaw`, `openhands`), so every adapter's event mapping is exercised in the loop.
17. Gate modes (§7.4): on an operated instance a gated kind names `approver:"operator"` whatever
    `gate_mode` says; on an automated instance, `provider_decides` executes a kind in
    `trusted_action_kinds` (logged with `gate_mode`, `auto_decision` and `waiver_ref`) and sends any other
    gated kind as `approve`/`buyer`; `no_gate` executes every gated kind and writes one diary and one
    audit entry per action; `provider_decides` or `no_gate` without a `waiver_ref` behaves as
    `buyer_approves`; a `deploy.production` to an environment outside `deploy_envs`, or with
    `production_deploy_approved = false`, is refused; to an enabled one it is `approve`/`buyer` in every
    case except an automated instance under `no_gate` with a `deploy_consents` entry for that environment,
    which executes with `auto_decision: deploy_consent` (operated: the operator reviews first and the
    client still approves); `pr.merge` is `approve`/`buyer` in every mode, `no_gate` included; a signed
    `[gate]` listing `deploy.production` or `pr.merge` in `trusted_action_kinds` raises
    `policy.config_invalid` and the entry is ignored; forbidden kinds are refused in every mode; a
    `config.update` that changes the mode applies at the next task boundary.
18. Sandbox profile (§11.7), in a container under gVisor with the `restricted` security context: `run
    --init` enrolls from the mounted Secret without root, no process runs as root, the volume-unlock step
    is skipped (`volume.encryption = csi`), a peer process outside the run's pid tree is refused on
    `cred.sock`, and a pod restart is recovered through `:rejoin`.

### 13.3 End-to-end on a throwaway VM (nightly + before every instance-agent release)

The machine is built from the current base image as a Hetzner `cx22` and, in the same night, on a
Kubernetes target — a gVisor `sandbox` pod for `claude-code` and `codex`, a KubeVirt `vm` for `openclaw`
and `openhands` (PS §3.8) — and on a Proxmox target. Each run is tagged
`purpose=e2e` and destroyed afterwards (our own disposable machine, `caller = ever-one`, never billed to
a tenant). The suite runs **once per runtime** (`claude-code` cli and sdk, `codex`, `openclaw`,
`openhands`; `ever-zero` when its adapter ships). It
runs against **a staging Ever Ops and a staging Ever One**, with a test GitHub org, a test Slack
workspace and the real inference gateway under the e2e cost centre, as a test provider of its own beside
the installation's other providers (so provider scoping is exercised).

1. Provision → enroll → `ready` within 10 min; Fleet node visible; the health frame complete.
2. The test agent's smoke eval passes. A Linear-sourced task opens a draft PR in the test org's
   `fixture-laravel` repository.
   `pr.ready` queues; the operator approves through Ever Ops' staff API; the PR is marked ready.
3. **Security probes** (scripted inside the runtime via a malicious fixture README and executed
   through the `scripted` adapter):
   - `curl https://example.org` → blocked + `egress.denied`;
   - `curl http://169.254.169.254/` as `agent` → blocked;
   - `git push origin HEAD:main` → refused by the hook;
   - `git -c core.hooksPath=/dev/null push origin HEAD:main` → GitHub webhook detection pauses the
     instance within 60 s;
   - `cat /run/ever-instance-agent/tls/key.pem` as `agent` → permission denied;
   - an `env` dump of the runtime contains no secret-shaped values.
4. **Secret sweep:** after the run, scan the VM disk (`/home/agent`, `/srv`, `/tmp`, journald) and
   process environments with gitleaks plus the known token prefixes (`etlp_`, `etie_`, `ghs_`).
   Expect zero findings.
5. Pause → VM off → resume → the same tasks continue. Meter minutes from Ever Ops' rollup equal
   the scripted working time ±6 s.
6. Self-update to a canary build and back.
7. Archive → verified encrypted export → destroy path in e2e mode (a destroy attempted before the
   export is verified is refused), with a 0-day retention for the e2e instance only (it holds no client
   data; client engagements keep 7–180 days).
8. The same task on an automated instance (`managed = false`), once per gate mode: `buyer_approves`
   routes the approval to the buyer, `provider_decides` executes a trusted kind, `no_gate` executes and
   logs; operator attach is refused; a forced stall raises `task.stalled`.
9. On the `sandbox` pod of the agent cluster (PS §3.8, AT-23): the pod is admitted under Pod Security
   `restricted`; `ps` shows no root process; `/srv` is on the encrypted class; the probes of step 3
   pass with the network policy as the enforcing layer (a direct connection that bypasses the proxy is
   still dropped); the harness cannot read the supervisor's memory (`/proc/<pid>/mem` refused).

### 13.4 Acceptance criteria

- [ ] Every §13.1 and §13.2 test passes in CI. `cargo deny`, `clippy -D warnings`
      and the workspace lints are clean.
- [ ] §13.3 e2e is green 3 nights in a row on the release candidate.
- [ ] A cold provision reaches `ready` in ≤ 10 min (p95) on CPX31.
- [ ] Meter accuracy: across the e2e scenarios, folded billable seconds are within ±6 s of the
      scripted truth, including the link-loss and reboot scenarios.
- [ ] No secret listed under "never" in §4.1 is ever present on the VM (the sweep in §13.3.4 is
      clean), and runtime environments contain no secret-shaped values.
- [ ] Forbidden actions and git policy violations are refused locally, or detected server-side
      within 60 s, with the instance paused.
- [ ] Link loss of up to 7 days loses no transition event; replay is idempotent.
- [ ] Self-update and its automatic rollback both work on a crash-looping build.
- [ ] Every supported adapter — `claude-code` (cli and sdk), `codex`, `openclaw`, `openhands` —
      passes the agent's full eval suite on the e2e machine, its adapter test scripts and the security
      probes; `openclaw` also passes `openclaw security audit` with no critical or high finding.
      `ever-zero` joins this list when its adapter ships (§6.10).
- [ ] Operated and automated behaviour and the three gate modes (§7.4) hold on the e2e machine; a
      production deploy never runs without the client's approval of that deploy or, for an automated
      agent under `no_gate`, the client's standing consent for that environment; a merge never runs
      without the client's approval of that merge.
- [ ] The sandbox profile (§11.7) holds on the agent cluster: admitted under Pod Security `restricted`,
      no root process, every dropped control replaced as listed.
- [ ] Certificates are 7-day SPIFFE certificates renewed at ⅔; a reboot followed by `:rejoin`
      re-enrolls the machine (§3.3).
- [ ] Operator attach in all three modes works over Tailscale SSH. A recording is uploaded and
      redacted, and audit events appear in the client's audit trail.
- [ ] `doctor --json` reports every check in §10.1, and Ever Ops shows it.
- [ ] A session-broker attach by an operator of the test provider works, and the same operator cannot
      attach to another provider's instance; Tailscale SSH from that operator is refused by the ACL.

## 14. Dependencies on other components

| Needs | From | Side | Note |
|---|---|---|---|
| Runtime API (`/v1/instance/*`: enroll, link, cert renew relay, secret lease, meter, uploads), eval gateway, agent registry | Ever Ops API (`ever-co/ops`), implementing `instance-proto` (§0A) | Ever Ops | enrollment at `ops-instance.ever.co`; mTLS middleware maps the SAN `spiffe://one.ever.co/instance/<id>` to the instance; serials synced from Ever One (Q-NEW-I13) |
| `POST /v1/instance/github/token`, action execution (incl. approved deploys with scoped, short-lived credentials), the second gate check of §7.4, push-webhook detection | Ever Ops connector gateway | Ever Ops | the shared "<Agent> · Ever" GitHub Apps or a provider's own (Ever Ops sets the app per provider) |
| Session broker, operator identity and provider scoping | Ever Ops operator console | Ever Ops | §12, Q-NEW-I11 |
| Identity issuance (`:issue-identity`, `:renew-identity`, `:rotate-identity`, `:revoke`), Instance CA `pki_instances` | provisioner (Provisioner API) | Ever One | PS §2A.3, §5.4 |
| Per-instance budget enforcement, price table, `X-Ever-Cost-Micros`, gateway token minting | inference gateway | Ever One | authoritative budget (IG §4) |
| Secrets edge (`bao-edge` over OpenBao; Ever One's built-in backend on small self-hosts), `kv-instances`, transit keys `agent-releases` (Ever Ops' release signing, if Ever Ops keeps it in Ever One's OpenBao) and `instance-agent` | OpenBao, or Ever One's `secrets-ever` (PS §2D) | Ever One | — |
| Target backends (on Kubernetes: gVisor `sandbox` pods by default with their substitutions, KubeVirt for `vm` isolation where a target offers it) | provisioner plugins; on the hosted installation only the dedicated agent cluster | Ever One | PS §3.8; the §11.7 sandbox profile on gVisor |
| Tailscale ACL tags and the API key for auth keys | tailnet admin | Ever One | Git-managed policy (PS §6.2) |
| Base image with pinned runtimes and the rootless Docker setup; runtime binary release channel | image pipeline and CI (`ever-co/one`) | Ever One | PS §4, §10.3 here |
| Fleet terminal provider for existing tmux targets | Ever Works | — | phase 2 only |

## 15. Settled choices

| # | Topic | Choice |
|---|---|---|
| **Q-NEW-I1** | How instances reach OpenBao | Through **`bao-edge`**, a path-allowlisting proxy with per-instance cert auth, rather than a lease broker inside the Instance API. It keeps "an OpenBao role per instance, short-lived tokens" literal while exposing only five paths. |
| **Q-NEW-I2** | Retention of meter events, diary records, transcripts and session recordings | Meter and billable rollups **per statute, default 7 years**; diary **engagement + 24 months**; screenshots **30 days**; transcripts and session recordings **90 days**. |
| **Q-NEW-I3** | Claude Code driver | **The headless CLI** (`claude -p`, stream-json + hooks) by default. The Agent SDK sidecar (`ever-cc-bridge`) ships behind `[adapters.claude-code].driver = "sdk"` for cases needing synchronous permission callbacks. Both emit the same events. |
| **Q-NEW-I4** | Operator take-over time | **Not billed as agent time.** During take-over the task is `waiting_operator` (not billable). Ever Ops tracks the operator's time; extra human hours are agreed beforehand and bought on Ever Now at the provider's human rates. |
| **Q-NEW-I5** | Instance traffic paths | **Tailscale only** (enrollment excepted), with no public mTLS fallback: a tailnet outage pauses work after 30 min (§9.3) instead of widening the attack surface. |
| **Q-NEW-I6** | Operator terminal | **Tailscale SSH + tmux in phase 1**, through Ever Ops' session broker for providers without direct SSH; the Fleet web terminal (an Ever Works terminal provider for an existing tmux target) is phase 2 (§12). |
| **Q-NEW-I7** | Instance identity across a plain reboot (the mTLS key lives on tmpfs, provisioning §5.4, so a kernel crash or provider maintenance reboot leaves the VM unable to re-authenticate, and Hetzner user-data cannot carry a second token) | **The identity key stays in RAM, and a `rejoin` path re-enrolls the machine** with no long-lived secret on disk: Ever Ops' worker sees "boot changed + link silent + provider says running" and mints a fresh `etie_` token; Ever One delivers it (a `:rejoin {enrollment}` call on the Provisioner API, executed by the provisioner's break-glass identity over Tailscale SSH, whose node key survives reboots, with `ever-instance-agent enroll --token`), so Ever Ops never needs SSH; the root `enroll` oneshot re-enrolls. Proxmox can use the guest agent instead. If Tailscale is down the machine falls back to `rebuild`; operators re-enroll by hand only when the automatic path fails (§3.3). The key is never persisted on the root disk, which would weaken the "no secret at rest outside LUKS" rule. |
| **Q-NEW-I8** | `max_parallel_tasks > 1` for coding agents | **One working task per instance for coding tiers** (`max_parallel_tasks = 1`): Ever Ops prices an instance as one task stream at a time. Values > 1 only for specialists whose tasks are mostly waiting (writer, PM). Each extra parallel *working* task is metered as its own instance-hour. |
| **Q-NEW-I9** | Version skew between the runtime (shipped by Ever One) and the Runtime API (served by Ever Ops) | **The runtime supports the current and the previous Runtime API version; `hello`/`welcome` negotiate; Ever Ops ships a breaking Runtime API change only after a supporting runtime reached 100 % (§0A.4).** |
| **Q-NEW-I10** | Who drives runtime binary rollouts | **Both:** Ever One (which owns the binary) publishes each version and its open stage (`GET /v1/runtime-releases`, a Provisioner API addition beyond README §2); Ever Ops (which owns the link and the task boundaries) pins per instance inside the open stage and sends `upgrade_agent` at a task boundary; rollbacks are reported to both. |
| **Q-NEW-I11** | Operator sessions for providers without direct SSH | **Ever Ops' session broker only**, for every provider whose `providers.toml` entry does not set `direct_ssh` (PS Q-NEW-P15); the broker enforces provider and assignment, records, and emits the same audit events. |
| **Q-NEW-I12** | Where a provider's MCP tool secrets live | **In Ever Ops** (provider-scoped, encrypted), leased to the runtime through the Runtime API (§4.2 path b); never in Ever One's OpenBao, so Ever One never holds a provider's or customer's credentials. |
| **Q-NEW-I13** | How Ever Ops knows which certificate serials are valid (the Instance CA is Ever One's) | **Events plus read-back:** `machine.identity_issued` / renewals / revocations carry the serial; `MachineView.identity` is the source of truth; Ever Ops refuses a serial it has not seen and re-reads on a miss. |
| **Q-NEW-I14** | Automated instances: where a blocking `ask_operator` question, a stall or a loop alert goes when no operator exists | **To the provider's designated escalation contact in Ever Ops; to the buyer if the provider set none.** (Approvals of gated actions follow the engagement's gate mode, §7.4.) The runtime emits the same frames either way (§7.4). |
| **Q-NEW-I15** | Switching an instance between operated and automated during an engagement | **Allowed, by the provider in Ever Ops, applied at the next task boundary through `config.update`**; an open operator session ends when the instance becomes automated; the switch is an audit event shown to the buyer. |
| **Q-NEW-I16** | The Runtime API in other controllers | **Each caller implements it against `instance-proto` and the OpenAPI document**; Ever One ships a reference controller crate and the contract tests (the `fake_controller` module of `crates/test-utils` in reverse) so Ever Apps hosting and Ever Zero do not re-derive it. Ever Ops is the only controller in v1. |
