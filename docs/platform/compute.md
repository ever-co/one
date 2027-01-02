---
title: "Compute"
description: "Choose the durable runner and server sandbox for hosted projects — per project and as a team default — with the creds-free local floor always one click away."
sidebar_position: 9
---

The **Compute** page in Ever One™ selects the two execution backends the platform uses to run your hosted projects: the **durable runner** (which hosts the console and re-bake jobs) and the **server sandbox** (where heavy or untrusted server-side work runs). You choose them per project and set team-wide defaults, and the creds-free local floor is always available.

:::note[Selection tokens only]

The control plane stores *which* backend is selected — never a credential and never any content. Backend credentials are supplied by name via environment variables (or the [Ever Secrets](/platform/secrets) seam), and the sandbox selection is mirrored from your project's own `ever.yml`.

:::

## Standalone compute

To try a VM, a one-job CI runner or a disk snapshot without an app, see the [rental simulator](/platform/rentals). It uses test resources and does not change your project defaults. To bring an existing machine into your fleet, use [connected accounts](/platform/connected-accounts) or enroll a server you control.

## Durable runner

Hosts the interactive console and the automatic re-bake jobs.

| Backend | Notes |
|---|---|
| `triggerdev` | the hosted default |
| `rivet` | opt-in; the provisioning gate is `RIVET_TOKEN` (`RIVET_ENDPOINT` is non-secret runtime config) |
| `temporal` | opt-in; the provisioning gate is `TEMPORAL_API_KEY` (`TEMPORAL_ADDRESS` / `TEMPORAL_NAMESPACE` / `TEMPORAL_TASK_QUEUE` are non-secret runtime config) |
| `process` | the creds-free floor — always works, nothing to provision |

The durable runner is a pure platform hosting selection; it lives only in the control plane (`Workspace.defaultDurableRunner` / `Project.durableRunner`) and has no `ever.yml` counterpart.

## Server sandbox

Where heavy or untrusted server-side runs execute.

| Backend | Notes |
|---|---|
| `node:vm` | the locked, OSS-only default |
| `agentos` | OSS opt-in; the provisioning gate is `AGENTOS_TOKEN` |
| `vercel-sandbox` | commercial opt-in; the provisioning gate is `VERCEL_TOKEN` (`VERCEL_TEAM_ID` / `VERCEL_PROJECT_ID` are non-secret runtime config) |

The sandbox selection is a `ever.yml` fact: choosing one writes `sandbox.provider` into your project's own data repo (a reviewable commit, Git first) and mirrors the token into Postgres.

## Resolution and honest status

Effective backend = **per-project override → team default → framework creds-free default** (`process` / `node:vm`). Each page shows an honest provisioning chip per backend: a selected-but-unprovisioned backend surfaces a distinct *cannot connect* state rather than a silent fall-through or a fabricated success. Team defaults are org-admin-gated.

## Across all projects

Beyond the per-project and team-default views, the org-wide **Compute** view (`/org/compute`) lists every project in the active org with its *effective* durable runner and server sandbox (the selected token, its source — per-project / team-default / framework-default — and an honest provisioning status), alongside the org defaults. Each row links to that project's Compute page.

## In an Ever Zero repo, with the `0` CLI

The **sandbox** selection is a `ever.yml` fact the Ever Zero CLI, `0` ([which is which](/#two-command-lines)), reads over the same data:

```bash
0 config --set sandbox.provider=node:vm   # select the server sandbox (writes ever.yml)
0 providers list                          # every seam the kernel resolved → winning impl
0 ui                                      # render this exact execution view locally
```

:::note[The durable runner is hosting-only]

It lives entirely in the control plane (`Workspace.defaultDurableRunner` / `Project.durableRunner`) and has no `ever.yml` counterpart, so there is no local `0 config` key that selects it — it is chosen on the Compute page. (A framework-level durable-execution selection is specified but not yet implemented; feature 055 is Draft.) Locally, the creds-free `process` floor always runs.

:::

Cancelling the hosted platform leaves your `sandbox.provider` fact in your registry intact, and the local `process` / `node:vm` floor keeps every project runnable — the dashboard is a convenience, never a requirement.

## Servers and the node agent

A server you add (bring your own, a managed machine, or a node of a connected cloud) runs the **node agent**: `ever-one connect` in the `ever-one-runner` image, or the `ever-node` binary, which is the same agent without the platform. The agent authenticates with the server's token, which Ever One stores only as a hash and shows once.

**Adding a server of your own as an action.** `POST /v1/compute/servers` adds one, as it always has. The action `compute.servers.create` (through `/v1/actions`, the CLI and MCP, with `compute:manage`) adds a `byo` server the same way and answers its token and install command once, with its node target. The assistant offers it too: a call to it waits for the person's confirmation, and the answer to that confirmation shows the token and install command once, in the console. It also takes:
- `labels`, with the rules of `compute.servers.labels.set`: at most 64;
- `provider` and `provider_ref`, the machine's provider and its id there, when the machine was found in a connected account. `provider` is one of the providers installed here (a cloud, or the provider of a connected account), which the action's schema lists; another is refused, and the answer names the installed ones. **Removing a `byo` server never calls a provider**, so the machine itself is left as it is. A `byo` server for a machine that is already one of the workspace's live servers the platform made (a `cloud` or `managed` one with the same `provider` and `provider_ref`, which the platform set) is refused (`409`), naming that server: one machine is not two servers;
- `request_key`, a key for this creation. Calling again with the same key and the same input answers the same server, with `repeated: true` and no token (the token was shown once already); the same key with another input is refused (`409`), and the answer names the fields that differ, never a value. A key is free again once its server is removed.

A server's view (`GET /v1/compute/servers` and `/v1/compute/servers/{id}`, and its page in the console) shows `provider` and, for a machine in the team's own account (an adopted `byo` server, a `cloud` one), its id there as `provider_ref`. A `managed` server's machine is in the installation's account: its id there is not shown. There is no server view on the CLI or MCP: they reach actions, and no action reads a server.

**A request key belongs to the workspace, not to its caller.** Keys are unique per workspace among live servers, whoever sent them; the request keys elsewhere in Ever One are their caller's own. So another member with `compute:manage` who sends the same key and the same input gets the same server's id (with no token: nothing a member cannot list); with another input, a `409`; and a member can take a key another caller is going to send (a plugin's keys are predictable: an adoption's is `acc_…:adopt:<the machine's id>`) and block that creation until the server made with it is removed. It is so because two callers racing to make the same server, two people adopting the same machine at once, must get one server, not two.

**When the first answer was lost.** A repeat answers no token, and the repeat's answer (`next`) says how to enrol the machine without it:
- issue the server a new token with the action `compute.servers.token.rotate` (`server`), or `POST /v1/compute/servers/{id}/token`. The old token stops working at once: a link it opened is closed (code `token_replaced`, on whichever replica holds it; that token never links again), and an enrolment issued before the rotate (an SSH bootstrap's one-time token, say) can no longer be used. The agent process that held the old token no longer counts as the server's one live process, so an agent started with the new token links at once. The answer shows the new one and the install command once. Like `compute.servers.create`, the action is on `/v1/actions`, the CLI, MCP and the assistant (where it waits for the person's confirmation, whose answer shows the new token once);
  - with `unless_linked_before: true` the action issues a token only while the server's agent has **never linked**, judged under a lock on the server from its own record of the agent's first link. Otherwise it answers `rotated: false`, `linked_before: true` and no token, and the agent keeps its own (an adoption asked again uses this, so it never cuts a working agent off);
  - the action refuses a **`managed`** server (`409`, saying why): its agent runs in the platform's own account, where you cannot restart it with a new token, so the server would stay offline. Remove it and add another instead. The REST route, which the console's **Rotate token** uses after a warning, still rotates it;
- or enrol it over SSH (`compute.servers.ssh.set`, then `compute.servers.bootstrap`), which never needs the token in hand.

### The link

The agent keeps one outbound connection to Ever One, the **link**, next to the runner-job poll that existed before. The server never has to accept a connection: a machine behind NAT or a firewall that allows outbound HTTPS works the same way.

- **Transport.** A WebSocket to `/v1/compute/link` (subprotocol `ever-node.v1`). When a proxy refuses WebSockets, the agent sends the same frames over plain HTTPS (`/v1/compute/agent/frames`) and tries the WebSocket again every five minutes. `ONE_AGENT_LINK` picks `auto` (the default), `ws`, `long-poll` or `off`.
- **Liveness.** Each side sends a frame at least every 5 seconds; a link silent for 15 seconds is closed and the server shows offline. Reconnects wait 1 second, doubling to at most 60, with jitter.
- **Any replica.** With several replicas of Ever One, a server's link lives in one of them; a command issued in another reaches it through the database and its answer comes back the same way. When the replica holding a link stops, the node is unreachable until its agent reconnects, which it does at once to a replica that is up.
- **One live agent per server.** A second agent process for the same server is refused while the first is alive; an agent that stopped cleanly is replaced at once.
- **Bounded.** Results of commands are never dropped. Log and metric batches wait in a bounded queue; when it is full the oldest batch is dropped and counted, and the counts are reported to Ever One.
- **No terminal bytes.** Interactive sessions never travel on the link: the link only opens them, and the agent dials the console relay as runner agents do.

The server list (`GET /v1/compute/servers`) shows each server's `link` (`mode`: `ws`, `long-poll` or `offline`, since when, and the agent's version) and its `facts`. `GET /v1/compute/servers/{id}` reads one server the same way. `GET /v1/compute/servers/{id}/link-history` lists when its link came up, went down or was refused, with the reason (`bye: shutdown` for an agent that stopped, `silent` for one that stopped answering, `lost` for a dropped connection, `revoked`, or the refusal's code and message), newest first; the last 200 events are kept.

### Facts

On every link the agent sends what it knows about its host: kernel, distribution, cgroup version, whether systemd runs, the container engine and its version, CPU model and count, memory, data disks with their free space, public and private addresses, GPUs, the virtualization and the cloud provider when the machine names one. The container packaging reads the host's files where `ONE_AGENT_HOST_ROOT` points (the host's root mounted read-only) and the engine at `ONE_AGENT_ENGINE_SOCKET` (default `/var/run/docker.sock`). The facts feed the server's node target: its architecture, region, GPU flag, CPUs, memory and disk.

### Commands

Other parts of Ever One reach a node through commands sent over its link: a name, a JSON payload and an idempotency key. The agent runs a key once (sending it again returns the first answer), refuses a command it does not handle (`unsupported`) or one that arrives after its expiry (`expired`), and runs at most 16 at once (`busy` beyond). Today the agent handles `facts` and `engine.info`; the commands later features add are listed in the protocol crate `ever-one-node-proto`, each with the feature that defines it.

### Long operations are tasks

A command that may take longer than one round trip (installing the engine, pulling an image) runs on the node as a **task** named by its idempotency key. The agent answers `accepted` at once and keeps the task's state on the server's disk, so sending the same key again, after a reconnect or a restart of the agent, answers where the task stands and never runs it twice: `accepted` while it runs, its result once it succeeded, its failure once it failed. `task.status { key }` reads a task and `task.clean { key }` removes a finished one and what it left behind; a key can run again after that. A task the agent's restart cut short is reported failed. A failure says the step that failed, the end of its output and what to do next.

### Host health

The agent checks its host every 10 seconds: free disk space and inodes where the engine keeps its data, its clock against Ever One's, whether Ever One's host name resolves, and whether the container engine answers. Ever One never logs in to a server to check it. A problem counts only after 5 readings over at least 30 seconds, so a probe that flaps never does. While one counts, the server's node target is `degraded` and the server list shows it under `findings`. When it counts and when it clears, Ever One writes a `compute.node_checkup` event and tells the node's reconcile program. Facts that change on the host (memory, disks, a GPU) reach the node target within the same 10 seconds.

### Labels, roles and server groups

A server carries **labels**, `key=value` pairs with the syntax of Kubernetes node labels (an optional DNS prefix and `/`, then a name of up to 63 letters, digits, `.`, `_` and `-`), so a placement rule reads the same for a server and a cluster. Change them with `PUT /v1/compute/servers/{id}/labels` (action `compute.servers.labels.set`): a string sets a label, `null` removes it, and a label you do not name stays as it is. Ever One adds its own labels under `ever.`, which you cannot set: `ever.arch`, `ever.provider` and `ever.region` from what the server reports, and `ever.role=builder` for a server whose **roles** (`PUT /v1/compute/servers/{id}/roles`: `run`, the default, and `build`) include `build`. The server's node target carries both sets. On a cloud machine the agent also reads the provider's metadata address when it starts (150 ms at most per address, never from inside a container) and adds `ever.zone` and `ever.instance-type`; the provider and region it reads replace the hints from the machine's firmware. A server adopted from a connected cloud account that links from another machine than the one it was adopted as (its instance id differs from the server's `provider_ref`) raises the event `compute.server_ref_mismatch`.

A **server group** is a saved label selector: `PUT /v1/compute/server-groups/{name}` with `{ "selector": "tier=prod,zone!=a,gpu,!spot" }` (each part is `key=value`, `key!=value`, `key` for "has the label" or `!key` for "does not"). `GET /v1/compute/server-groups` lists the groups with the servers each selects now. A placement takes `"constraints": { "group": "prod" }` or `{ "selector": "tier=prod" }` and is refused on a target outside it.

### Agent updates

The node agent updates itself from **releases**. Each release is a version for an architecture, published on a channel (`stable`, `beta` or `edge`), with the binary's address, its SHA-256 and a signature by the installation's release key. Nodes pin that key at enrolment (setting `compute.agent_release_public_key`); a node without one takes no update.

- **Verified before use.** The agent checks the signature and the binary's SHA-256 before swapping the binary in; a mismatch changes nothing.
- **Kept until confirmed.** The previous binary is kept. A new version that has not stayed linked for a minute by its third start is replaced by the previous one.
- **Stepped.** An agent older than a release's `min_from` is told to update to that version first.
- **In waves.** Staff publish a release with `POST /v1/compute/agent-releases` (action `compute.agent.releases.publish`). It rolls out in waves to the linked nodes on its channel: one node, then 10 %, then the rest. Each wave must come back with the new version within 5 minutes (setting `compute.rollout_wave_timeout_s`), or the rollout halts and names the nodes that did not. `GET /v1/compute/agent-rollouts` lists the rollouts.
- **Per server.** `PUT /v1/compute/servers/{id}/agent` sets the channel the server follows and pins it to a version (`"pin": null` follows the channel again). The server list shows both under `agent`.

Only the host-service packaging updates itself; a containerised agent is updated by reinstalling it.

### Enrolment tokens

To add several machines without creating each server first, make an **enrolment token**: `POST /v1/compute/node-tokens` (action `compute.node_tokens.create`) with a `name`, and optionally `labels`, a server `group`, an agent `policy`, `uses` (how many machines it may enrol, 1 by default, 100 at most) and `expires_in_hours` (24 by default, a week at most). The answer shows the token and its install commands once; install the agent with `ONE_AGENT_ENROLL=<token>` on each machine.

Each machine that enrols with it becomes a server of the workspace, named `node-…`, with the token's labels, the labels its group's selector asks for (so it is in the group from the start), and the token's policy as its own. A token whose labels contradict its group's selector is refused when you make it.

Every use a token still has counts against the workspace's server limit until the token expires or is revoked (`DELETE /v1/compute/node-tokens/{id}`), so a token never enrols past the limit. `GET /v1/compute/node-tokens` lists the tokens with their uses and expiry, never the tokens themselves.

### Agent policy

A server's **agent policy** says what its agent sends (`metrics`, `logs`), what it masks before anything leaves the host (`masking`: names of variables, labels or arguments, `*` as a wildcard), how it takes updates (`update_mode`: `automatic` or `approve-first`; `pinned_version`), whether it may change anything on the host (`read_only`), and how often what runs on it is scanned (`discovery_enabled`, `discovery_period_s`, 60 seconds to a day, 15 minutes by default).

You set a policy at four levels; the most specific one decides each value:

1. the server itself: `PUT /v1/compute/servers/{id}/policy`;
2. a server group (`policy` on `PUT /v1/compute/server-groups/{name}`), for every server its selector matches;
3. a rule: `PUT /v1/compute/policy-rules/{name}` with a `selector`, a `position` and a `policy`;
4. the workspace's default: `PUT /v1/compute/policy`.

At each level a key you leave out is inherited from the next level, and `null` **clears** it: the server gets Ever One's built-in value, whatever a less specific level says. `GET /v1/compute/servers/{id}/policy` answers the policy the server runs by, where each value came from (`node`, `group:db`, `rule:edge`, `default`, `built-in`), and every level as set.

The server's agent gets its policy over its link when a level changes. A server that was offline catches up when it connects again: it reports the policy it holds, and Ever One sends the current one when they differ. An agent rollout skips a server whose policy pins another version, and one on `approve-first` until you pin it to the release (`PUT /v1/compute/servers/{id}/agent`).

### What the agent refuses

The agent checks every command itself before it runs, after the check that Ever One signed it for this server. Whatever Ever One asks, the agent refuses:

- any command that changes the host while the server's policy sets `read_only` (reads, and changing the policy itself, still pass);
- touching `/boot`, `/dev`, `/proc`, `/sys`, `/etc/shadow`, `/etc/gshadow`, `/etc/sudoers`, `/etc/sudoers.d`, `/etc/ssh` or `/root/.ssh`;
- writing anywhere but its own directories (`/var/lib/ever-one`, `/run/ever-one`, `/etc/ever-one`, its state directory) and the folders you adopted into Ever One;
- removing a folder you adopted (Ever One may change what is in it, never remove it);
- any path with a `..` part.

Each refusal says why, in the command's answer and in the server's audit file (`audit.log` in the agent's state directory).

### What runs on a server

`GET /v1/compute/servers/{id}/inventory` (action `compute.servers.inventory`, `compute:read`) reads the server's containers, stacks, volumes, networks and images over the agent's link, as they are now. Nothing is stored. The server page shows it as **Containers**; see [Servers](deployments.md#servers) in the deployments guide.

### Uninstall the agent

`POST /v1/compute/servers/{id}/uninstall` (action `compute.servers.uninstall`) removes the node agent over its link. With `"dry_run": true` it answers the plan and changes nothing. Every step is listed: what is removed, what is left and why, and the agent's own stop at the end.

- **Workloads keep running** unless you pass `"workloads": "delete"`. Workloads are the containers, networks and volumes Ever One labelled `ever.managed=true`.
- **Only what was installed is removed.** The agent and its installer record everything they create on the host. The uninstall removes those entries, and only where Ever One puts things: `/etc/ever-one`, `/var/lib/ever-one`, `/run/ever-one`, the binary `/usr/local/bin/ever-node`, the unit `ever-one-agent.service`, and engine objects named `ever-one-*`.
- **Two host accounts are left.** As a host service the installer also makes the group `ever-edge` and the system user `ever-app-gateway` (no login, no home), the node's app gateway's user, whose primary group it is. Only the edge proxy and the gateway may reach the gateway's sockets, so the group must hold that user alone: the installer reports a group of that name with other members, and the agent starts no app gateway until it has none. The uninstall leaves both, with the commands that remove them (`sudo userdel ever-app-gateway`, then `sudo groupdel ever-edge`), because the gateway's files carry their ids.
- **The agent stops last.** As a host service it disables and removes its unit; in a container it removes its container. A containerised agent sees the host read-only, so its settings directory and its own volume are left, and the plan gives the command that removes them.
- **Asking again is safe.** Pass `request` (an id of your own) to read the state of the same uninstall instead of starting another.

The server stays in the list, offline, until you remove it.

### Node identity

On its first link the agent makes a key pair that never leaves the server (ECDSA P-256), sends a certificate request with the server's token (`POST /v1/compute/agent/certificate`), and gets back:

- a **node certificate** from this installation's node CA, valid for 30 days and renewed at two thirds of its life. It names the server as `spiffe://<installation>/node/<server id>`, where the installation is the host name of Ever One's public URL, so a server answers to one installation only;
- Ever One's **command key**, which the agent pins.

From then on:

- **Every `hello` is proven.** It carries the certificate and a signature by the node key over the server, the agent's boot id and the time (two minutes either way). Ever One links only the server's current certificate, and the token alone no longer links a server that has one. An agent that lost its key, or whose certificate was replaced, asks for a new one with the token.
- **Every command is signed.** Ever One signs each command for the one server it is sent to; the agent refuses (`forbidden`) any command that is not signed by the key it pinned, including one signed for another server or changed on the way.
- **The server keeps its own record.** The agent appends a line to `audit.log` in its state directory before and after every command and for every refusal: when, the command's name, id and key, and who asked. Payloads are never written. A person on the server can see what Ever One did there without asking Ever One.

The server list shows each server's `identity`: whether it has a certificate, until when, and when it was revoked.

**Revoke a server** (`POST /v1/compute/servers/{id}/revoke`, action `compute.servers.revoke`) when its machine may be compromised: its link closes at once (within 15 seconds on every replica of Ever One), its handshakes are refused and it never gets a certificate again. A revocation cannot be undone; to bring the machine back, remove the server and add it again.

### Secrets on the node

The agent keeps the last state it was asked to run in its state directory (`desired.json`, readable by root only), so that it can keep workloads as they were while Ever One is unreachable. That file holds references to secrets, never their values: the agent refuses to keep a document with a secret value in it. A secret that a workload needs as a file is written only under a tmpfs (`/run/ever-one/secrets`), never to the server's disk.

### Attach a server over SSH

Instead of pasting the install command on the server, you can let Ever One install the agent over SSH. SSH is used once per step of the bootstrap and closed after each; once the agent has linked, everything goes over the link.

1. **Tell Ever One how to reach the server** (`PUT /v1/compute/servers/{id}/ssh`, action `compute.servers.ssh.set`): the host (an IPv4 or IPv6 address or a DNS name), the port, the login user (`root`, or a user with passwordless `sudo`), optionally one jump host and the host key you expect (`SHA256:…`). Either upload a private key (Ed25519 or ECDSA, without a passphrase) or let Ever One generate an Ed25519 key and add the public key it returns to the user's `~/.ssh/authorized_keys`. The private key is sealed and never shown again.
2. **Start the bootstrap** (`POST /v1/compute/servers/{id}/bootstrap`, action `compute.servers.bootstrap`). It is a durable program you can follow under Operations:
   - **connect** — without an expected host key, the key the host presents is pinned; a host whose key differs from the pinned one is refused before anything is sent;
   - **validate** — read-only checks (see below); a failing host stops here, with nothing changed;
   - **confirm** — when the report has warnings, the program waits for you (`programs.signal wake`);
   - **install the engine** — Docker Engine from its upstream repository (its signing key checked by fingerprint), unless a supported engine already answers; an engine you installed is never downgraded or reconfigured;
   - **baseline** — unattended security updates, the cloud-metadata cut-off for containers, a firewall baseline that keeps SSH, 80 and 443 open (only where `ufw` or `firewalld` exists), and time sync; each can be switched off per server (`baseline` in step 1);
   - **install the agent** — its settings (Ever One's URL, a single-use enrolment token, the image) go to a root-only file through standard input, and the agent container starts;
   - **wait** for the agent to enrol and link (five minutes);
   - **remove the key** — a key Ever One generated is removed from `authorized_keys` and forgotten (unless you asked to keep it for SSH repair).
3. **Read the result** (`GET /v1/compute/servers/{id}/ssh`): the SSH settings (never the key), the pinned host key, the last validation report, and for a user who is not root the sudoers drop-in the bootstrap needs.

Every command the bootstrap runs on a host is a fixed script built into Ever One: nothing you type is ever part of a command. Values travel on the command's standard input, and no secret is ever in an argument list.

**Rotating the key** (`POST /v1/compute/servers/{id}/ssh/rotate`): a new key is installed with the old one, must log in, and only then is the old key removed. A rotation whose test login fails keeps the old key working. `DELETE /v1/compute/servers/{id}/ssh/key` makes Ever One forget the key. While a bootstrap or a key rotation of the server runs or waits, both of which connect with the key, it answers `409` (worth asking again once that program has ended), naming the program; end it first with `programs.cancel` (`POST /v1/programs/{id}/signal/cancel`) to forget the key at once.

#### Validation

The same checks run in the bootstrap and as the agent's `doctor` command: Linux on x86_64 or aarch64, kernel 5.10 or later, cgroups v2, systemd, a supported distribution (Debian 12+, Ubuntu 22.04+, RHEL, AlmaLinux and Rocky 9+, Fedora, Amazon Linux 2023, openSUSE Leap 15.6+, Raspberry Pi OS 64-bit), at least 1 vCPU and 1 GiB of memory, 10 GiB free where the engine keeps its data, a supported engine version when one is installed, a clock within a minute of Ever One's, and `sudo` without a password for a user who is not root. Ports 80 and 443 in use, a clock a few seconds off or not synchronised, and a distribution that derives from a supported one are warnings. Each finding names a fix.

### The node sandbox

`tools/node-sandbox` builds a disposable Linux node: `ever-node` on Debian 12, run against the Docker host's engine. `bash tools/node-sandbox/build.sh` builds it and prints the image name; with `ONE_NODE_SANDBOX_IMAGE` set to that name, `cargo test -p ever-one-server --bin ever-one -- e2e::sandbox` links a sandbox node to a test Ever One from behind the engine's NAT, with no published port.

### In the console

**Infrastructure → Servers** lists the team's servers, live (the list is read again every 30 seconds, because "online" means heard from in the last 90 seconds), with **Add server** and, in each row's menu, **Use as team runner**, **Rotate token** and **Remove**. A server's name opens its page:

- **Connection**: online or offline, when it was last seen, the link (WebSocket or plain HTTPS, since when), the agent's version, the runner id and the server id to copy, and for a machine in the team's own account its provider and its id there.
- **Host**: the facts its agent reported (system, kernel, architecture, CPU, memory, container engine, cgroup and init, disks with their free space, addresses, GPUs, virtualization, cloud).
- **As a target**: its node target, with its health and labels, linked to Targets.
- **Jobs it ran**: the builds and other tasks among the team's 50 newest that ran on it.

The same three actions are buttons at the top of the page. **Infrastructure → Cloud providers** connects and disconnects the clouds the installation offers. **Team settings → Compute** keeps the team's default runner and sandbox and each project's choice, and counts the servers and connected clouds with links to their pages. The old address of Targets (`/settings/compute/targets`) still opens it.

### Workloads on a server

A resource placed on a server runs in the server's container engine (Docker Engine; Podman through its compatible socket). Each project-environment gets its own network, and replicas are named after their process and its definition, so a new image or setting replaces them and a new replica count does not.

Every container starts hardened: all capabilities dropped, `no-new-privileges`, the engine's default seccomp profile, no host network or process namespace, at most 4096 processes, and memory reserved at half its limit. A container that runs as root, because neither the process nor its image names a user, is shown with a `runs-as-root` warning.

A process of the `app` kind can ask for more, field by field (there is no free-form engine flag):

| Field | What it does |
|---|---|
| `gpu` | `all`, or a count: the server's GPUs, passed through. The target must have the `gpu` capability. |
| `runtime.cap_add` | Capabilities added back by name (`NET_BIND_SERVICE`). The engine's default set is allowed everywhere; any other needs privilege. |
| `runtime.sysctls` | Namespaced kernel parameters only (`net.*`, `kernel.shm*`, `kernel.msg*`, `kernel.sem`, `fs.mqueue.*`). |
| `runtime.devices` | Host devices (`/dev/fuse`, `/dev/x:/dev/y:rwm`). Needs privilege. |
| `runtime.shm_mib`, `runtime.tmpfs` | The size of `/dev/shm`; tmpfs mounts with their size. |
| `runtime.init`, `runtime.stop_signal`, `runtime.hostname`, `runtime.extra_hosts` | A tiny init as PID 1, the stop signal, the host name, extra `/etc/hosts` entries (`name:address`). |
| `runtime.ulimits` | `nofile`, `nproc`, `memlock` and the other `ulimit`s, each with `soft` and `hard`. |
| `runtime.read_only_root` | A read-only root filesystem. |
| `runtime.privileged` | A privileged container. Needs privilege. |

**Privilege** (a privileged container, host devices, a capability outside the default set) is allowed only on a workspace's own servers, never on platform targets: placing such a resource elsewhere is refused with the capability `privileged_allowed`, and each placement that uses it writes an audit row (`compute.placement_privileged`).

The node checks each replica itself: a readiness probe decides when it serves, a failing liveness probe restarts it, and a process that keeps restarting shows as degraded with a `crash-loop` condition (`oom-killed` when it ran out of memory). While One is unreachable the node keeps what it was last given running and records what it corrected.

A resource on a server takes its phase from the server itself: the agent sends what runs for a workload the moment it changes (and everything every five minutes), and the resource turns `running`, `deploying` or `degraded` within seconds, without waiting for a rollout to say so.

A workload's log lines stay where the engine keeps them, on the server, and are read from there: by process or replica, the last lines, or after a line already seen (a cursor), so a reader resumes without a repeat or a gap. Reading them needs the server's agent to be linked.

## Targets

A **target** is a place workloads run. The target registry lists where a workspace's things can run, and a resource's placement is checked against it. A resource is rolled out to its target by a durable program that survives restarts. Targets, placement policies, plans and rollouts are in the console, and on the API, the CLI and MCP.

### In the console

**Infrastructure → Targets** lists the team's own targets and, on a second tab, the ones offered to it: name, kind, health, region and architecture, labels. A target opens to what it can do (protocols, public ingress, volumes, the replica limit, logs, exec, metrics), how it is offered (its isolation level, whether it is dedicated to the team), and a **Remove** button for a target the team registered itself. A server's target is removed with its server, from the server's page. Targets are registered with the CLI or the API; the page lists and removes them.

The **Placement policy** section of the same page shows the version in force, in words, and saves a new version: the allowed kinds and regions, the least isolation a shared target must have, and an hourly cost limit. Earlier versions stay listed.

On a project's **Resources** page each resource says which target it runs on. **Place** (or **Move**) picks the target, with the architecture when the target runs several; a refusal is shown with the rule that refused it. **Plan and roll out** opens the dry run, line by line with its warnings, and its **Roll out** button starts the rollout; the resource's phase follows it live. A rollout that failed or was canceled is said under the resource. On the **Environments** page each environment has its default placement, which new resources take. A rollout is also a row of the **Deployments** list, marked Rollout, with its resource, its release and, when it failed, why.

### What is a target

| Kind | Where it comes from |
|---|---|
| `node` | Every server under **Servers** is a node target. It is created with the server, carries its name, and goes when the server is removed. It cannot be removed on its own. |
| `kubernetes` | Every cluster attached with `kubernetes.attach` ([Kubernetes](/platform/kubernetes)) is a `kubernetes` target. It carries what discovery found (versions, routes, autoscaling, storage, node architectures) and the verbs its adapter serves (logs, exec, metrics where the cluster has the metrics API, calling a process). Detaching the cluster removes it. |
| `gitops` | Every repository attached with `kubernetes.gitops_attach` is a `gitops` target. A release placed on it becomes one change request, and with an observer it shows what the cluster runs. Staff attach platform `gitops` targets, which offers make available to workspaces. |
| hand-made `kubernetes` or `gitops` | `compute.targets.create` still makes one of these kinds as a placeholder, with no cluster or repository behind it: its adapter refuses work on it. Attach a cluster or a repository instead. |
| `fake` | The in-memory target for tests. It can be created only where the fake adapter is enabled (`ONE_DEPLOY_FAKE=1`), never in production. |

Each target shows its **health**, **capabilities** and **capacity**:

- A node's health is its server's heartbeat. The agent beats every 20 seconds; a node silent for 60 seconds (three beats) is `unreachable`, one that never connected is `unknown`. Nothing is done to what runs there: an unreachable node keeps its target and its server.
- A node's capabilities are the facts its agent reported: the architecture (`x86_64`, `arm64`) and the server's region. Its capacity is the CPUs and memory reported. No verb (`exec`, `logs`, `metrics`) is claimed until the node adapter exists.
- A target's settings (`config`) never hold a secret value: a key that names a credential (`token`, `password`, `secret`, `kubeconfig`, `private_key`, `credential`) is refused.

### Whose targets

A target with a workspace is that workspace's own. Members with `compute:read` see it; `compute:manage` creates and removes it. No other workspace can list, read or remove it: a direct request answers 404.

A **platform target** belongs to no workspace: it is capacity the installation runs. A workspace sees one only through an **offer**, made by staff to that workspace or to every workspace on a plan. A workspace that is offered a platform target sees its kind, health, capabilities, capacity and its own offer (the isolation level the target enforces for it: `trusted`, `hardened`, `sandboxed` or `vm`; and whether the capacity is dedicated), and never what is behind it. An offer to exactly one workspace and to no plan is **dedicated capacity**: no other workspace sees it.

Staff (elevated, with the `compute` staff scope) create platform targets, offer and withdraw them, and list every platform target of the installation with its offers. The servers of the installation's platform workspace (`ONE_PLUGIN_CONFIG={"compute": {"platform_workspace": "<workspace id>"}}`) are platform targets; the workspace that is offered one cannot see or touch the server.

### Placing a resource

A [resource](/platform/resources) runs where its **placement** says: `{ "target": "tgt_…", "constraints": { … } }`. A resource that names no placement takes its environment's `default_placement`.

A placement is checked when a resource is created, moved or cloned, and when an environment's default placement is set. The rules run in this order and the first one that fails is the answer:

1. **The caller's rights.** The caller may use the workspace's targets (`compute:read`).
2. **Scope and offer.** The target is the workspace's own, or a platform target offered to it. A target of another workspace answers exactly as one that does not exist.
3. **The workspace's placement policy** (below).
4. **Capabilities.** Everything the resource's workload needs is something the target can do: TCP and UDP ports, routes (HTTP), public ingress, volumes, the replica count. The refusal names the capability, for example ``capability `protocols.udp` ``. This rule needs the workload, which exists when the spec compiles as it stands (an image named by digest); with an image named by tag it is checked at rollout instead.
5. **Constraints** the placement states: `arch` (one architecture, or a list of which the target runs any), `region`, and `labels` (each `key=value` on the target). An unknown constraint is refused, so a typo never reads as "no constraint".

When only the spec of a resource that is already placed changes, the target must still be able to run the new workload (rule 4); the policy and the offer are not applied again.

### Placement policy

A workspace may restrict where its resources are placed:

| Rule | Refuses a target that… |
|---|---|
| `allowed_target_kinds` | is of another kind |
| `allowed_regions` | is in a region outside the list, or states no region (data residency) |
| `min_isolation` | is a platform target offered below this isolation level (`trusted`, `hardened`, `sandboxed`, `vm`); the workspace's own targets are its own capacity and pass |
| `max_hourly_cost_micro_usd` | states an hourly cost above it; a target that states none passes |

A refusal names the policy's version and the rule: ``placement-policy v3: rule `allowed_regions`: …``.

The policy is **versioned**. Setting it writes a new version; the newest applies to the next placement, older versions stay for audit, and resources that are already placed are not touched. A rule left out of a version is not applied, and an empty version allows everything again. A workspace without a policy allows everything the other rules allow.

### Plan: a dry run

`POST /v1/resources/{id}/plan` answers what rolling the resource out would change on its target, and changes nothing: no release is cut, no row is written, the target is only read. The plan has one line per process (`create`, `update` in place, `replace`, `delete` or `noop`, with the reasons), one per route and volume, and warnings such as "this restarts 2 processes". `noop` is true when the target already runs exactly that, `disruptive` when something would be restarted or removed.

Without a body the plan is for the spec as it stands. With `{ "release": "rel_…" }` it is for an existing release of the resource, which is how a rollback is previewed.

### Rolling a release out

`POST /v1/deployments/rollouts` with `{ "resource": "res_…" }` rolls a resource out to the target it is placed on. It cuts a release from the spec as it stands (or takes the one named in `release`), records a deployment (`dpl_…`, with `resourceId`, `releaseId` and the target) and starts the program `deployments.rollout`:

1. **resolve** the release, the resource and its target;
2. **plan** what applying would change;
3. **apply** it;
4. **wait** until the target runs exactly the release with every replica ready, looking every 2 seconds, for at most `timeout_seconds` (600 by default, 10 to 3600);
5. **switch**: the release becomes the resource's `current_release_id` and its phase `running`. `observed_generation` becomes the generation the rollout started from when the release was cut from the spec as it stands; an older release rolled out again does not move it.

Each step is safe to run again, so a platform restart in the middle repeats nothing: the target is changed once and the release goes live once.

- **One rollout per resource at a time.** A rollout that is running is never interrupted. A release that arrives meanwhile queues behind it (the answer says `"queued": true`) and starts when it ends.
- **Cancel** (`POST /v1/deployments/{id}/cancel`) ends the rollout at its next step and puts back what ran before: the previous release is applied again, and the deployment turns `canceled`. A queued rollout that is canceled never runs. A cancel that arrives after the switch changes nothing: the release is live.
- **A rollout that fails** (the target refuses the workload for good, ends the rollout itself, or the release is not ready in time) also puts the previous release back; the deployment turns `error` and its `message` says why. A server's agent ends a rollout itself when a new replica crash-loops or cannot start; the rollout then fails at once, not at its timeout, and the message names the process, the cause and the evidence (`` `web`: crash-loop: exit 1 after 3 restarts ``). A first deploy that fails has nothing to go back to and is left on the target for you to look at.
- **An unreachable target is waited for**, never failed: the rollout pauses and goes on when the target answers again. What already runs there keeps running.
- While a replace is in progress the previous definition keeps answering; it stops only once the new one is ready.

The deployment's status follows the program (`queued`, `building`, `ready`, `error`, `canceled`), a terminal status never changes, and the rollouts of one resource are listed with `GET /v1/deployments?resource=res_…`. The program itself, step by step, is on the [programs](/platform/operations) surface under the id the start answers with.

### Moving a resource

Changing a resource's placement (`POST /v1/resources/{id}/move`) raises its generation; the next rollout carries the move out. It creates the workload on the new target, waits until it is ready there, makes it live, and only then removes it from the old target, so the two are never both stopped. A canceled or failed move removes what it started on the new target and never touches the old one. A resource that holds data refuses a move between targets (`data-move`): moving data is its kind's own operation.

A target cannot be removed while resources are placed on it or an environment names it as its default placement (`target-in-use`): move them first.

### API, CLI and MCP

Every operation is one action, served on each surface.

| Route (under `/v1/compute`) | Action | Needs |
|---|---|---|
| `GET /targets?scope=all\|workspace\|platform` | `compute.targets.list` | `compute:read` (`scope=installation`: staff) |
| `POST /targets` | `compute.targets.create` | `compute:manage` (`scope: "platform"`: staff) |
| `GET /targets/{id}` | `compute.targets.get` | `compute:read` |
| `GET /targets/{id}/capabilities` | `compute.targets.capabilities` | `compute:read` |
| `DELETE /targets/{id}` | `compute.targets.delete` | `compute:manage` |
| `POST /targets/{id}/offers` | `compute.targets.offer` | staff |
| `DELETE /targets/{id}/offers?workspace=…` or `?plan=…` | `compute.targets.unoffer` | staff |
| `GET /placement-policies` | `compute.placement_policies.get` | `compute:read` |
| `POST /placement-policies` | `compute.placement_policies.set` | `compute:manage` |
| `POST /v1/resources/{id}/plan` | `resources.plan` | `resources:read` |
| `POST /v1/deployments/rollouts` | `deployments.rollouts.start` | `deployments:create` |
| `POST /v1/deployments/{id}/cancel` | `deployments.cancel` | `deployments:write` |

```bash
ever-one targets list                         # this workspace's targets and those offered to it
ever-one targets get tgt_…                    # one target
ever-one targets capabilities tgt_…           # what it can do and has room for
ever-one kubernetes attach --name eu-cluster --kubeconfig ./eu.kubeconfig  # a cluster becomes a target
ever-one targets delete tgt_…
ever-one targets offer tgt_… --workspace <id> --isolation hardened  # staff
ever-one placement-policy show                # the policy in force and its versions
ever-one placement-policy set --region eu-central --kind kubernetes --min-isolation hardened
ever-one placement-policy set                 # an empty version: everything allowed again
ever-one resources plan res_…                 # dry run: what a rollout would change
ever-one resources plan res_… --release rel_… # the same for an existing release
ever-one resources rollout res_…              # cut a release and roll it out
ever-one resources rollout res_… --release rel_… --timeout-seconds 300
```

The MCP tools are `compute__targets__list`, `compute__targets__get`, `compute__targets__capabilities`, `compute__targets__create` and `compute__targets__delete` (and the two offer tools for staff), `compute__placement_policies__get` and `compute__placement_policies__set`. Changes are announced on the workspace's `compute:` topic as `compute.targets_changed`; a node's health change is written down and announced within half a minute.

## Workload targets: the seam for adapter authors

Spec 024 also adds the seam every target is reached through: one contract for adapters, an in-memory target and a conformance suite.

### One contract

`crates/contracts/deploy` (module `workload_target`) defines the `WorkloadTarget` trait. An adapter serves one target kind (`node`, `node-pool`, `kubernetes`, `gitops`, `zero-runtime`, `vm-host`, `fake`) and answers the same verbs for the target-neutral workload spec of the [resource model](/platform/resources):

| Verb | What it does |
|---|---|
| `plan` | Compares the desired workload with what `observe` reported and returns a plan: one line per process, route and volume (`create`, `update-in-place`, `replace`, `delete`, `noop`) plus warnings ("this will restart 2 process(es)"). It may read the target and never writes. |
| `apply` | Makes the target hold the plan's workload, from whatever it holds now. An idempotency key the target has seen changes nothing and answers `replayed`. |
| `observe` | Reports each process (definition hash, desired and ready replicas, image digest, restarts, last exit, state, conditions) and the routes and volumes held. During a replace the process is reported with its new definition, and what still runs of the old one as `previous`. Only an observation says a workload is running. |
| `logs`, `exec`, `metrics` | Read a running workload over bounded channels; a log read resumes after a cursor. |
| `destroy` | Removes the workload; one that is already gone is a success. |
| `export` | Hands back the workload's portable artefacts. |

Errors are typed, because the caller acts differently on each: `transient` (retry with the same key), `unreachable` (wait: the workloads keep running), `capacity`, `invalid` and `unsupported`.

**Capabilities are a closed set.** A target states its architectures, protocols, public ingress, volumes, GPU, replica limit and which of `exec`, `logs`, `metrics` and `jobs` it has. A capabilities document with an unknown key is refused as input; a stored one from a newer release reads with that key absent. A verb whose capability is false answers `unsupported`, so the two cannot disagree. Keys and verbs that later specs own are optional and absent until an adapter reports them.

Adapters register in `WorkloadTargets` by kind. The `TargetDirectory` slot, filled by the `compute` plugin, is how an adapter plugin registers its own targets (asking again returns the same target), removes them, issues an agent's single-use enrolment token and reads a target's facts, without depending on the plugin that owns the registry. No agent links to a target yet.

### The in-memory target

`deploy-fake` registers `WorkloadFake` for `fake` targets with the same switch as the fake deploy target (`ONE_DEPLOY_FAKE=1`); never in production. It behaves like a small real target: a new process is ready only after it was observed, a replace keeps the previous definition serving until the new one is ready, and apply and destroy are idempotent by key.

A fake target's `config` selects a fault profile:

| `profile` | Behaviour |
|---|---|
| `normal` | No faults. |
| `slow` | Every call takes a few milliseconds and readiness takes more observations. |
| `flaky` (with `p`, optional `seed`) | Each call fails with probability `p`; half of the failing writes have already taken effect. |
| `crash-mid-apply` | The first attempt of every apply stops halfway; a retry with the same key finishes each change once. |
| `partition` (with `partition_ms`) | Unreachable for that long, then answers. |

`config.capabilities` replaces the fake's own capabilities, to build a target that lacks a protocol, volumes or a verb. The fake counts what it was asked and what it changed, which is how a test proves that a dry run wrote nothing.

### The conformance suite

`crates/compute-conformance` holds one set of scenarios every adapter passes: deploy one process, deploy a whole workload (two processes, a route, a volume where the target has them), update the image, update configuration only, scale up and down, a failing health check is not ready, a crash loop is degraded, roll back (also out of a rollout that never became ready, while the previous release keeps serving), logs are bounded and resume, exec round trip, metrics are present, destroy leaves nothing, export reads back, apply is idempotent by key, and an unreachable target is paused rather than failed.

An adapter joins by implementing the suite's `Harness` (its adapter, a fresh target, two builds of the conformance image, a way to cut the target off) and one line in a test file of that crate, which generates a test per scenario. A scenario that needs `logs`, `exec` or `metrics` is skipped only when the target does not claim that capability, the adapter names the skip, and the verb answers `unsupported`; any other mismatch fails the build. The suite runs on the fake under every fault profile:

```bash
cargo test -p ever-one-compute-conformance
```
