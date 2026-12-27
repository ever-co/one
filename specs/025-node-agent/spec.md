# Spec H04: The node agent — any Linux server becomes an Ever One node

**Parents:** [H03](../024-compute-targets/spec.md) (a server is a `node` target), [target architecture](../hosting/01-target-architecture.md) §5.1.

---

## 1. What this adds

The agent `ever-one connect` runs **runner jobs** on a server. H04 makes it the **node agent**: the one process on a
server through which Ever One installs, runs, observes and reaches workloads. Server rows, tokens, enrollment, the
`connect` command, long-poll job delivery and the meters stay as they are.

| Piece | Where |
|---|---|
| **SSH bootstrap**: One connects once over SSH, validates the host, installs the engine and the agent | `compute` plugin, program `servers.bootstrap` (H02); SSH client crate (`russh`, Apache-2.0) |
| **Server validation**: OS, architecture, kernel, cgroups v2, disk, ports, time sync, engine version | the agent's `doctor` command, run by bootstrap and on demand |
| **Node identity**: mutual TLS with a node CA, beside the server token | `compute` plugin + the Instance CA design of spec 018 |
| **The link**: one persistent outbound WebSocket multiplexing commands, events, logs and metrics; long-poll kept as fallback; interactive sessions dial the console relay instead (decision 9) | `crates/runner-agent` (`connect` grows a `link` module); `compute` plugin endpoint `/v1/compute/link` |
| **The command channel** the node adapter (H05) and others use: apply, observe, logs, exec, metrics, files, edge config, mesh peers, and every later spec's commands; the dispatcher reaches the One replica that holds a node's link | a versioned protocol crate `crates/contracts/node-proto` (dispatcher slot `NodeCommands`, filled by `compute`) |
| **Self-update** from signed releases; uninstall | agent + `compute` plugin |
| **SSH key management** (per-server keys, user keys, rotation) and **reaching hosts behind NAT** | `compute` plugin; the agent dials out, so NAT needs nothing extra |
| **Server groups and labels** used by placement (H03) and the scheduler (H26) | `p_compute.servers.labels`, mirrored to the node target |

## 2. User scenarios

1. **Attach a VPS over SSH (P1).** A user enters `root@203.0.113.10`, picks "Ever generates a key" (they add the
   shown public key to `authorized_keys`) or uploads their own private key; One connects, runs validation, shows
   the report, installs Docker Engine (if absent) and the agent, closes SSH, and the server appears `healthy` with
   its facts. *Test:* `node-sandbox` (a disposable VM/container with sshd) end to end; the SSH session is closed
   after install (sshd log).
2. **Attach without giving SSH access (P1).** The user copies the one-line install command (`docker run … ever-one-agent
   … connect` or the binary form) and runs it on the server; the server appears. *Test:* the existing install path, plus
   the new link.
3. **A home-lab box behind NAT (P1).** The same one-line install on a machine with no public address; it becomes a
   node and serves through the edge only if it has public ingress or a tunnel (H06 decides); workloads, logs and
   terminal work regardless. *Test:* sandbox with outbound-only networking.
4. **Validation fails clearly (P1).** On a host with cgroups v1, 2 GB of free disk, port 80 taken and the clock 3
   minutes off, the report lists each finding with a fix, and bootstrap stops before changing anything. *Test:*
   sandbox fixtures per finding, and a passing host as control.
5. **Agent upgrade (P2).** A new agent release is published; nodes update in waves (1, then 10 %, then all), each
   verifying the signature, keeping workloads running during the restart. *Test:* sandbox, workload answers
   throughout.
6. **Removing a node (P2).** The user removes a server; One drains it (H05), offers an export, stops the agent and
   removes its files; containers of workloads already moved are gone; nothing else on the host is touched.
   *Test:* sandbox file and container inventory before and after.

## 3. Decisions

### 3.1 Packaging and install

1. **One agent, two packagings.** The agent stays the `ever-one connect` code path. Packagings: the container image
   (`ever-one-agent`, run with the engine socket mounted, host networking for the edge, and `/var/lib/ever-one` as
   state), and a **static binary** with a systemd unit for hosts where the agent must run outside the engine (VM hosts
   in H31, Podman hosts). Default: container for nodes, binary for VM hosts (Q-H04-1).
2. **Engine install** is part of bootstrap: Docker Engine from the distribution's or the upstream package
   repository (pinned major), or Podman when the user chooses it (H05 owns engine providers). An existing engine is
   used if its version is supported; bootstrap never downgrades or reconfigures an engine the user installed beyond
   the settings the report lists.
3. **Supported hosts** (validation refuses others with a clear message): Linux x86_64 and aarch64; kernel ≥ 5.10;
   cgroups v2; systemd; distributions Debian 12+, Ubuntu 22.04+, RHEL/Alma/Rocky 9+, Fedora (latest two), Amazon
   Linux 2023, openSUSE Leap 15.6+, Raspberry Pi OS 64-bit; at least 1 vCPU, 1 GiB RAM, 10 GiB free on the engine's
   data root.

### 3.2 SSH bootstrap

4. **SSH is used once per lifecycle step** (install, repair, uninstall), never as the steady-state control path.
   The bootstrap program (`servers.bootstrap`, H02) steps: `connect` (host key pinned on first use and shown to the
   user — the user can paste the expected fingerprint to pin before connecting) → `validate` → `confirm` (waits for
   the user if the report has warnings) → `install_engine` → `install_agent` (with a single-use enrollment token,
   the existing mechanism) → `wait_enrolled` → `disconnect`. Each step is a program state with its recorded result,
   so a failed step is retried or resumed, never the whole script; the console streams the step log live. Hosts
   are given by IPv4 or IPv6 address or DNS name with any SSH port. **No command is built from user input:** every
   remote command is a frozen literal embedded in the binary; values (host names, tokens, versions) travel on stdin or
   as files copied over SFTP, never interpolated into a command string, and secrets are never in an argument list.
5. **Keys:** "Ever generates a key" creates an Ed25519 pair per server; the private key is sealed in
   `secrets-ever` (envelope encryption, a declared `sealed_columns` entry) and used only by bootstrap programs;
   the public key is shown for the user to install. Uploaded private keys are sealed the same way. Keys can be
   rotated or deleted after install; with no key, repair/uninstall fall back to the agent link. Passphrase-protected
   keys and SSH agent forwarding are not supported in v1 (Q-H04-3).
5a. **No standing root credential:** once the agent has enrolled, bootstrap removes an Ever-generated public key from
    `authorized_keys` and deletes the sealed private key (default on, Q-H04-6; the user may keep it for SSH repair).
    Later repair and uninstall use the link; if the link is down the user adds a key again. **Rotation** uses two key
    slots: install the new key, test a login with it, then remove the old one, so a failed rotation never locks One
    out. The same two-slot rule applies to every credential with a remote copy that this spec manages.
6. **Non-root users** with passwordless `sudo` are supported; the report says when `sudo` needs a password (not
   supported; Q-H04-3). Jump hosts (`ProxyJump`) are supported with one hop. Bootstrap needs `sudo` only for the
   commands it lists: the report prints a sudoers drop-in limited to them, and bootstrap never installs a blanket
   `NOPASSWD: ALL` rule; after install, privileged work happens inside the agent, not in SSH command strings.
7. **Host baseline** applied by bootstrap (each reported, each opt-out per server): unattended security updates,
   the metadata cut-off unit (applied on every node, not only cloud-init ones), a firewall baseline that allows SSH, 80,
   443 and the engine's published ports (H30 owns the full policy), time sync.

### 3.3 Identity and the link

8. **Identity:** on enrollment the agent generates a key pair, sends a CSR, and receives a node certificate from
   the **node CA** (a separate CA from the Instance CA of spec 018, same issuance code; 30-day certificates renewed
   at two-thirds of life). The server token stays valid as a second factor for the link handshake and as the
   fallback credential for long-poll; rotating it is the existing `rotate` route.
8a. **Identity facts and server kinds:** the node certificate carries a URI SAN `spiffe://<installation>/node/<server
    id>` and names one installation, so a host is controlled by exactly one One installation; moving it is H37's
    `agent.reenroll`, never a second enrolment. Revocation = a flag on the server row checked at every handshake
    (certificates are short-lived, so the deny list stays small). Server kinds: `byo`, `managed`, `cloud` (exist) and
    `cluster-agent` (H07's in-cluster agent: same tokens, enrollment, heartbeat, link and one-live-agent rule;
    `hello.role = cluster`; excluded from BYO server minutes, the server limit and H03's node-target backfill).
9. **The link** is one outbound WebSocket to `<api>/v1/compute/link` with mTLS (the edge in front passes the client
   certificate or One terminates TLS for this path; deployment note in plan §4). Frames are a versioned protocol
   (`node-proto` v1): `hello` (facts, versions, boot id, advertised command set), `command`/`result` (request id,
   idempotency key from H02), `event` (container died, disk pressure, OOM), `logs` (batched), `metrics` (batched),
   `ping`. The frame type `pty` is **reserved and unused**: interactive sessions (terminal, exec, VM serial console,
   interactive runs) go through the console relay — the link carries only the open/close command (`exec.open` with a
   session token, H18), and the agent **dials the session** at `/rt/console/{id}` as runner agents do, so browser and
   agent meet on the replica that holds the session. Each side sends a frame (a `ping` when idle) **at least every
   5 s**, so H26 can mark a silent node `suspect` after 15 s. All queues are bounded; when the logs/metrics buffer is
   full the agent drops the oldest batch and counts the drop (reported in `hello`/`event`).
10. **Fallback:** if the WebSocket cannot be established (strict proxies), the agent uses long-poll for commands and
    HTTP POST for batches; interactive sessions use the relay in both modes. The console shows the link mode.
11. **One live agent per server** (the existing heartbeat rule: a second boot id while the first is alive is
    refused, and handed no job). Alive: heard from within 90 s, by its own requests only. A boot id that said
    goodbye is never alive again, whatever of it still arrives. Reconnects use exponential back-off with jitter
    (1 s → 60 s).
12. **Offline:** the agent keeps a local copy of its last desired state (`/var/lib/ever-one/desired.json`, no
    secrets: secret values are fetched just in time and held in memory, mounted via tmpfs where a file is required)
    and keeps workloads running; it reconciles local drift (a crashed container) against that state while offline.
12a. **Several One replicas:** a link terminates on whichever `serve` replica the agent reached. That replica records
     it in `p_compute.links (server_id PK, replica_id, connected_at)` (`replica_id` = H35's `one_replica` row) and
     `LISTEN`s on its own channel `one_node_cmd_<replica id>`. The dispatcher (any process: a worker's program, another
     replica) writes the command and `NOTIFY`s the holder's channel; the holder forwards it over the link and writes
     the result back for the caller. A replica that stops deletes its rows; a stale row (holder not heartbeating in
     `one_replica`) is ignored and the command waits for the agent's reconnect (`TargetError::Unreachable`).

### 3.4 Commands (the channel H05 and later specs use)

13. **`node-proto` v1 command set:** `doctor`, `facts`, `engine.info`, `apply` (a node-level desired state: containers,
    networks, volumes for the processes placed here — H05 defines the content), `observe`, `logs.tail`,
    `logs.range`, `exec.open|close` (H18: session rendezvous, decision 9), `files.list|read|write` (H18; restricted to
    volumes and declared paths), `edge.apply` (H06), `mesh.apply` (H26), `task.status|clean` (decision 13a),
    `agent.update`, `agent.uninstall`. **Later specs extend the set** additively; versions are negotiated in `hello`
    (the agent advertises what it supports, a command it does not know answers `unsupported`, and One plans only with
    advertised commands — capabilities, H03). Known extensions and their owners: `config.lease` (H09); `probe.http`
    (H10); `build.run|cancel|prune` (H11); `volume.*` and `transfer.*` (H13), with `encrypt_to`/`upload`/`identity_ref`
    on `volume.stream_out|stream_in` (H15; backups run as H19 system runs, not a separate backup command);
    `logs.range` cursors, `metrics.ring`, `probe.run` (H16); `exec.open` rendezvous fields, `tcp.open`, more `files.*`
    (H18); `apply.jobs[]`, `run.start|cancel|attach` (H19); `http.call` (H21; H07's in-cluster agent implements the
    same verb); `hello.role = cluster` and `kube.*` (H07); `mesh.apply` payload and `services.apply` (H26); `k8s.*`
    (H28); `db.postgres.*` (H29); `posture`, `harden.apply`, `firewall.apply`, `guard.bans`, `host.patch`,
    `runtime.install` (H30); host-mode `host.*`, `vm.*`, `image.ensure`, `volume.*` (H31); `net.apply` and VM volume
    commands (H32); `objects.apply` (H34); `system.apply|observe` (H35); `agent.reenroll`, `aliases.set`,
    `adopt.stop|restore` (H37, plan-scoped: decision 14).
14. **Authorisation inside the agent:** the agent executes only commands signed into a session with One's
    certificate pinned at enrollment (no command from any other origin); `exec` and `files` commands carry the
    requesting principal for the audit trail the agent echoes back. Commands that act outside `ever.managed` objects
    (H37's `adopt.stop|restore`) carry a plan id that One signed into the session after the person confirmed it; the
    agent refuses any object not listed in that plan.
13a. **Long-running host operations are tasks:** a command that may outlive one round trip (engine install, image
     pull, volume stream, host patch, VM work) runs as a task whose id is the H02 idempotency key, with states
     `not_started`, `in_progress`, `succeeded`, `failed`. Re-sending the same key returns the current state instead of
     starting again; progress streams as `event` frames; `task.status { key }` answers after a reconnect or agent
     restart (tasks are journalled in `/var/lib/ever-one/tasks/`), and `task.clean { key }` removes a finished task's
     leftovers explicitly.

### 3.5 Updates and removal

15. **Self-update** follows release channels (`stable`, `beta`, `edge`, as H35's instance channels: from `main`,
    `stage` and `develop`; a node defaults to its installation's channel); binaries and images are signed by the
    image pipeline key (spec 020) and verified before use; updates roll out in waves per installation (1 node, 10 %, the rest) with
    automatic halt when a wave's nodes do not report healthy within 5 minutes. Users can pin a version per server.
16. **Uninstall** (`agent.uninstall` over the link, or SSH when the link is down and a key exists): stop and remove
    agent-owned containers, networks and volumes **only when the user chose to delete workloads**; otherwise leave
    workloads running (constitution III, "uninstalling the node agent leaves running containers running") and remove
    only the agent, its state and the systemd unit.

### 3.6 Labels, groups, facts

17. **Facts** (the heartbeat's `info`, clipped): kernel, distribution, cgroup version, engine and version, CPU model and
    count, memory, disks (size/free per mount), public and private addresses (IPv4/IPv6), GPU presence, architecture,
    virtualization type, region hint (from provider metadata when available). Facts feed the node target's capabilities
    (H03 decision 7). The agent re-sends full facts whenever its boot id changes, so a reboot or reinstall is noticed
    without polling, and One re-verifies the node's workloads then.
17a. **Host probes and debounced health:** the agent runs probes locally and pushes results: disk and inode pressure,
     disk health where the kernel exposes it (SMART/NVMe), clock offset, DNS resolution over IPv4 and IPv6, outbound
     reachability of One, engine responsiveness. One does not open sessions to hosts to check them; it debounces (a
     finding counts after 5 readings over at least 30 s) and then flips the node target's health and signals the
     node's reconcile program (`checkup`), which decides what to do. Findings appear on the server page and as H17
     events.
18. **Labels** (`key=value`, user-set and system-set `ever.arch`, `ever.provider`, `ever.region`) on servers;
    **server groups** are saved label selectors used by placement and pools. A server's **roles** (`run`, `build`;
    default `run`) are a field, mirrored as the system label `ever.role=builder` when `build` is set (H11's builder
    selector). Selectors use the same `key=value` syntax as Kubernetes node labels (H07), so placement rules move
    between targets.

## 4. Acceptance criteria

- **A-H04-1** Existing BYO/managed/cloud server flows and meters pass unchanged (existing tests).
- **A-H04-2** SSH bootstrap end to end on `node-sandbox` for Debian, Ubuntu, Alma and an aarch64 image; the SSH
  session ends after install.
- **A-H04-3** Validation findings (each of decision 3's requirements) are detected on fixtures with a passing control.
- **A-H04-4** Host key pinning: a changed host key aborts with a clear error (MITM test).
- **A-H04-5** The link carries commands, logs and metrics concurrently while an `exec.open` session runs through the
  relay; a slow consumer does not block commands (bounded queues; drop counters exposed); no `pty` frame is ever sent
  (protocol test).
- **A-H04-6** Long-poll fallback works with WebSockets blocked by a proxy in the sandbox.
- **A-H04-7** Offline for 10 minutes: workloads keep serving; a container killed while offline is restarted by the
  agent; on reconnect the node reports drift and converges.
- **A-H04-8** Commands from an origin other than the pinned One are refused (forged-certificate test).
- **A-H04-9** No secret value is written to the node's disk outside tmpfs (filesystem scan after a deploy with
  planted secrets; a deliberately written file proves the scan works).
- **A-H04-10** Self-update in waves halts when a wave is unhealthy (fault-injected release); signature mismatch
  refuses the update.
- **A-H04-11** Uninstall with "keep workloads" leaves containers running and removes only agent artefacts (inventory
  diff).
- **A-H04-12** Facts, labels and groups appear on the node target; capabilities update within one heartbeat; a boot-id
  change re-sends full facts.
- **A-H04-13** A sandbox node with outbound-only networking (no inbound port, behind NAT) enrols, runs a workload and
  answers logs and an exec session.
- **A-H04-14** Hostile values (quotes, `$(…)`, backticks, newlines, `;`) in every user-supplied bootstrap field leave
  the executed remote command list byte-identical to a control run (recorded on the sandbox's sshd); no secret
  appears in any argument list (process-list capture during bootstrap).
- **A-H04-15** With three One replicas, a command for a node whose link is on replica B issued from a worker on
  replica A arrives once and its result returns (fault test: B dies → the command waits as `Unreachable` and completes
  after the agent reconnects to C).
- **A-H04-16** Each side of an idle link sends a frame at least every 5 s (fake clock); a silenced agent is noticed
  within 15 s.
- **A-H04-17** A task re-sent with the same key after an agent restart reports its journalled state and does not run
  twice; `task.clean` removes its leftovers.
- **A-H04-18** A probe finding flips node health only after 5 readings over ≥ 30 s (flapping fixture stays healthy);
  the node's reconcile program receives one `checkup`.
- **A-H04-19** After enrolment the generated key is gone from `authorized_keys` and from One (default); a rotation
  that fails its test login keeps the old key working.
- **A-H04-20** A revoked node's handshake is refused; a certificate naming another installation is refused.

## 5. Not in this spec

What runs on the node (H05); the edge (H06); the mesh (H26); host firewall policy beyond the baseline, host patching
(`host.patch`) and the sandboxed runtime install step (H30); interactive sessions, which only open over the link (H18);
VM host mode (H31); provider APIs that create servers (H27; DigitalOcean exists); the content of each later spec's
commands (decision 13 names their owners); moving a server to another installation (H37).

## 6. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H04-1 | Agent packaging default | Container (`ever-one-agent`) for nodes; static binary + systemd for VM hosts and Podman hosts. |
| Q-H04-2 | The node CA and the Instance CA | Separate CAs, the same issuance code (different trust domains: customer servers and Ever's agent machines). |
| Q-H04-3 | Password `sudo`, passphrase keys, SSH agent | Not in v1; the report explains how to enable passwordless `sudo` for the bootstrap user. |
| Q-H04-4 | Windows or macOS nodes | Not supported (Linux only); the report says so. |
| Q-H04-5 | Where bootstrap installs the engine from | Upstream package repository for Docker Engine (current major); distribution packages for Podman. |
| Q-H04-6 | Ever's generated SSH key after enrolment | Removed by default (no standing root credential); the user can keep it for SSH repair. |
| Q-H04-7 | Link liveness interval | A frame at least every 5 s each way (H26 marks a node `suspect` after 15 s, `lost` after 60 s). |
| Q-H04-8 | How commands reach the replica holding a link | Through Postgres: `p_compute.links` + a `NOTIFY` per replica (decision 12a); no extra broker (constitution VIII). |

## 7. Constitution check

I (the `compute` plugin + a protocol contract; engine and SSH behind providers/fakes) ✓ · II (`russh` Apache-2.0;
`rustls`) ✓ · III (uninstall keeps workloads; export offered) ✓ · IV (facts/health live; interactive sessions by the
console channel rules, through the relay) ✓ · VII (sandbox e2e with controls) ✓ · VIII (a node needs only the agent
and an engine; multi-replica routing through Postgres, no broker) ✓ · IX ✓ · XII ✓ · XIII (D-H0) ✓.
