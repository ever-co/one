# Spec H45: Sandboxes — an isolated computer by API for agents and untrusted code, which reaches only the hosts you allow and never holds your secrets

**Parents:** [H58](../079-microvm-machines/spec.md) (machines, `MicroMachines`, the egress hook, `EdgeSources`),
[H30](../051-security-isolation/spec.md), [H05](../026-node-runtime/spec.md), [H18](../039-terminal-files/spec.md),
[H12](../033-preview-environments/spec.md), [H09](../030-config-secrets/spec.md), [H44](../065-bindings-app-primitives/spec.md)
(decision 9), [H43](../064-functions/spec.md) (decision 20); the H45 row of the [README](../hosting/README.md).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The sandbox product**: sandboxes, exec sessions, files, ports, snapshots, checkpoints, holds, templates, warm pools, browser sessions, agent runs | new plugin `sandboxes`, schema `p_sandboxes` |
| **The runtime seam**: `SandboxRuntime` with providers `sandbox-machines` (H58: microVM or container), `sandbox-kube` (pods), `sandbox-fake`; slots `Sandboxes`, `AgentRuns` | new `crates/contracts/sandbox` (T1); three provider plugins |
| **The egress proxy for every workload**: allow-list by host name, DNS inside the policy, a log of every connection, live reload, secret substitution, the credential gateway | new plugin `egress` (`p_egress`); `ever-one egress`, a process the agent supervises; `crates/contracts/egress` (T1) |
| **`Process.egress` enforced, `inject[]` added** (H43, H44) | `crates/contracts/deploy::workload` (additive) |
| **Session repositories**: a Git repository per session, created by API, usable as a build source | new plugin `repos` (`p_repos`); provider `vcs-ever` of the `vcs` contract |
| **Tool servers for AI agents**: a template and the `oauth` route gate with One as the authorisation server | H22 template; `crates/contracts/edge` (additive); the `mcp` plugin's server |
| **SDKs** for TypeScript, Python and Rust; CLI `ever-one sandbox`; MCP tools | `sdk/sandbox-{ts,py,rs}`, `crates/server` |

## 2. User scenarios

1. **An agent runs untrusted code (P1).** With one API key an agent creates a sandbox, writes a file,
   runs it and streams the output; the code reaches no host outside `["pypi.org:443"]`; its request to an allowed
   API carries a key the code never saw. *Test:* S1, S10, E2, E7 on `node-sandbox`.
2. **Snapshot now, resume later (P1).** The agent pauses the sandbox; hours later one call resumes it in
   under a second with its processes alive (microVM), or starts it with its files where there is no virtualisation.
3. **A preview of a port (P1).** `ports expose 3000` returns `https://3000-<id>.<sandbox zone>`: `401` without the
   token, the page with it; a request to the paused sandbox wakes it.
4. **A persistent workspace with undo (P2).** A named sandbox keeps its disk for weeks, checkpoints every 15 active
   minutes, restores `v7` after a bad command, shows `v6` read-only; a snapshot seeds three forks.
5. **A coding-agent run (P1).** `ever-one sandbox run --repo acme/shop --prompt-file task.md` checks the repository
   out, runs the agent tool with a scoped model key and a Git credential held by the proxy, pushes branch
   `ever/run-7f3a` (and nothing else) and answers with the branch's preview URL (H12).
6. **A browser for an agent (P2).** `browsers.create` returns a debugging-protocol URL; an automation library
   connects, reuses the session for ten minutes, and loses it at its time-to-live.
7. **Any app's outbound traffic (P1).** Resource `api` declares a `network` binding and one `inject[]` rule: its
   containers reach only those hosts, the Network tab lists each connection, the key is in no container.

## 3. Decisions

### 3.1 Ownership and model

1. **Three plugins, none depending on another:** `sandboxes` (ids `sbx_` sandbox, `sbt_` template, `sbs_` snapshot,
   `sbp_` pool, `sbr_` run), `egress` (ids `egc_` connector; the proxy serves every workload, so it is not part of
   the sandbox plugin) and `repos` (`rep_`).
2. **A sandbox is not an H01 resource** (thousands, short-lived: H58 decision 3). It belongs to a workspace, project
   and environment, runs through the contract **`SandboxRuntime`** and is backed by one H58 machine with owner
   `sandbox`, or by one pod. Other plugins use slot `Sandboxes` (create, exec, files, destroy); app code uses the
   binding kind `sandbox` (reserved by H44 decision 5): a process with that binding creates and drives sandboxes of
   its own environment with its workload identity, no API key.
3. **Objects.**

   | Object | Key fields |
   |---|---|
   | Sandbox | `name?`, `template` \| `image` \| `snapshot`, `state`, `persistent`, `resources { cpus 2, memory_mib 2,048, disk_mib 8,192 }`, `timeout_s`, `idle_timeout_s`, `on_idle`, `env` (plain), `egress` (policy), `isolation`, `metadata` (≤ 64 pairs), `key_id`, `machine_id` |
   | Template | `name`, `source` (image digest, or `build { base, steps[] }`), `start_cmd`, `ready`, `resources`, default `egress`, `kind` (`generic`, `browser`, `agent`, `tool-server`); workspace or system |
   | Snapshot | `kind` (`disk`, `full`), `sandbox_id`, `name`, `bytes`, `expires_at`; a checkpoint is a snapshot with a version `v<n>` in a sandbox's history |
   | Exec session | `name`, `argv`, `tty`, `state`, `exit_code`; output ring 8 MiB |
   | Port | `port`, `auth`, `token_hash`, `url` |
   | Pool | `template`, `size`, `max`, `auto` |
   | Run | repository, base ref, branch, agent command, model access, limits, result (decision 35) |
4. **Create** takes a template (default `base`), an image digest or a snapshot. `name` is unique per environment among
   live sandboxes and makes `get_or_create` possible; `Idempotency-Key` as in H58 decision 9. The answer carries the
   state, the isolation obtained and the start path and time.

### 3.2 Lifetime

5. **States:** `creating`, `running`, `paused` (memory and disk kept; microVM only), `stopped` (disk kept, processes
   gone), `failed`, `destroyed`. **Two clocks, both enforced on the host** (H58 decision 18), so they hold with the
   link down: `idle_timeout_s` (300; 0 = never, by plan) and `timeout_s`, the longest continuous run (600; plan
   limits in decision 44; `extend` adds time). A sandbox is **active** while an exec runs, a session printed within
   the idle time, a connection is open on a port or a forward, a file transfer runs, or a hold exists.
6. **What happens at each clock.** Idle → `on_idle`: `pause` (default; `stop` where the engine has no memory
   snapshot), `stop` or `destroy`. Paused for `pause_ttl_s` (3,600) → `stopped`: two idle tiers, the second costs no
   snapshot of memory. `timeout_s` → `destroy` for ephemeral sandboxes, `pause` for persistent ones. An ephemeral
   sandbox paused or stopped for `delete_after_s` (86,400) is destroyed; a persistent one after 30 idle days unless
   `keep: true`. A warning event goes out 60 s before a destroy.
7. **Auto-resume.** Any call that needs a running sandbox (exec, files, a request to a port) on a `paused` or
   `stopped` one wakes it first and then runs; `auto_resume: false` answers `409 not_running` instead. A resume that
   finds its memory snapshot invalid is a cold start with files intact (H58 decision 33); `on_resume[]` commands
   restart what the sandbox needs.
8. **Keep-alive holds:** `holds.create { name, ttl_s ≤ 3,600 }`, also from inside through the platform socket (H58
   decision 27); the documented pattern is a 5-minute hold refreshed every minute, so a crashed agent frees it.
9. **How it runs.** Actions write the sandbox row and call `SandboxRuntime` inside their transaction; the runtime
   writes H58 intents and never calls a host (H02 decision 10a). Program `sandboxes.reaper` (per workspace) handles
   `delete_after`, snapshot expiry and orphans; `sandboxes.pool` refills pools; everything timed per sandbox is the
   host's timer.

### 3.3 Exec, files, ports

10. **Exec.** `exec { argv, cwd, env, user, tty, stdin, timeout_s, session, detach }` starts a process through the
    guest API. A command runs **independently of its client**: it has a session, `detach` leaves it running,
    `attach` from any process replays the ring and continues, `kill` signals the process group, `sessions.list`
    shows exit codes. **Transport:** every stream is an H18 session of kind `sandbox` (rendezvous at the console
    relay; ordered, lossless, bounded); `wait: true` on a command ≤ 60 s returns exit code, stdout and stderr (≤ 1 MiB
    each, a `truncated` flag beyond) in the HTTP answer. ≤ 64 sessions per sandbox. Default user `user` (uid 1,000),
    with `sudo` under `vm` isolation.
11. **Files** (whole file system, as the sandbox's user): `read` (range, stream), `write` (stream, mode; ≤ 10 GiB),
    `list`, `stat`, `mkdir`, `rename`, `remove`, `watch` (a stream of create, modify and delete events; ≤ 8
    recursive watches). They map to the guest API's `files` (H58 decision 26); bytes through One count as
    `EgressBytes` (H18 decision 22).
12. **Ports and preview URLs.** `ports.expose { port, auth }` adds a route through `EdgeSources` (H58 decision 44):
    host `<port>-<sandbox id>.<sandbox zone>` (one label under a wildcard certificate; zone setting
    `ONE_EDGE_SANDBOX_ZONE`, default the non-production zone of H06 decision 12; Q-H45-2), HTTP, WebSocket and
    server-sent events, `wake` on (H38's activator key `machine:<id>:<port>`). `auth`: **`token`** (default: a
    256-bit token shown once, stored hashed, accepted as a bearer header or once as `?ever_token=` exchanged for a
    host-scoped cookie; the edge compares hashes itself), `platform` (workspace members, H06 decision 4a), `oauth`
    (decision 39), `public` (needs `sandboxes:manage`). ≤ 16 ports. Raw TCP is reached with `ever-one sandbox
    forward` (H18 decision 23); public TCP is not offered. Every answer carries `X-Robots-Tag: noindex`.

### 3.4 Snapshots, fork, checkpoints

13. **A snapshot says exactly what it holds.** `disk`: every file change since the image (the writable layer), not
    mounted volumes, no processes; available on every runtime (pods: the declared workspace directory as an
    archive). `full`: disk plus memory and running processes; microVM only (`409 unsupported` elsewhere). A snapshot
    outlives its sandbox, seeds any number of new ones in the same workspace, expires 30 days after last use
    (0 = never) and is encrypted at rest (H58 decision 31).
14. **Fork** = create from a snapshot; `fork { count ≤ 16 }` on a running sandbox takes the snapshot in place and
    starts the copies while the original keeps running. A `full` fork resumes the copy with a new identity
    (`on_resume` runs); a `disk` fork boots fresh. Forks inherit policy and metadata, not ports, holds or timeouts.
15. **Persistent sandboxes and checkpoints.** `persistent: true` keeps the disk across stop and start. Checkpoints
    are disk snapshots in the sandbox's history: manual (`checkpoints.create { comment }`, also through the socket)
    and automatic (every 15 active minutes and at every pause and stop; the newest 5 kept). `checkpoints.restore`
    replaces the disk and restarts the sandbox: about one restart; it takes an automatic checkpoint first, so a
    restore can be undone. The newest 5 are mounted read-only at `/.ever/checkpoints/v<n>` from the next start.
    **Recovery point:** a host loss costs at most the changes since the last stored checkpoint.

### 3.5 Templates and warm pools

16. **Templates.** A template is an image digest or a build (`base` + ordered `steps[]`: `run`, `copy`, `env`,
    `workdir`, `packages`), built once by program `sandboxes.template_build`: the steps run **inside a sandbox** with
    the `packages` egress preset and no secret, the result is committed as an OCI image (H11's registry), and on
    microVM hosts H58's template service turns it into a booted snapshot, so create is a restore. Cache key = base
    digest + steps hash. System templates ship with One: `base` (a long-term-support Linux user land with Git, the
    common language runtimes and build tools), `browser`, `agent`, `tool-server`.
17. **Warm pools** (`sbp_…`: `template`, `size`, `max`, `auto`) keep unassigned, already prepared sandboxes. Members
    are `created` machines on microVM hosts (prepared, not started: they use no memory, and a claim is a restore) and
    running, idle containers elsewhere. **Claim:** a create for the pool's template takes one row with `FOR UPDATE
    SKIP LOCKED`, then personalises it (name, env, policy, grants, identity, metadata); a miss is a normal create,
    counted. **Target:** claim to ready p95 ≤ 300 ms. **Sizing:** fixed, or `auto` = claims per minute (30-minute
    average) × refill seconds ÷ 60, between `size` and `max`. **Cost:** running members bill the pool's workspace
    like any sandbox; prepared members bill only template storage. System pools for system templates bill nobody
    until claimed (Ever cloud only).

### 3.6 Isolation

18. **The strongest level the target offers is used; the caller may require more.** `isolation.min`: `sandboxed`
    (default) or `vm`; a target that cannot give it refuses with `422 isolation_unavailable`.

    | Target | Runtime | Level | Pause with memory |
    |---|---|---|---|
    | node with hardware virtualisation | H58 engine `firecracker` | `vm` | yes |
    | node without it | H58 engine `container` under H30's sandboxed runtime | `sandboxed` | no: stop keeps the disk; a warm pool hides the start |
    | BYO node without the sandboxed runtime | H58 engine `container` | `hardened` or `trusted` | no; only with `isolation.min: none`, audited, shown as "container isolation" |
    | Kubernetes target | one pod, RuntimeClass `gvisor` or a VM-backed class (H30 decision 6) | `sandboxed` or `vm` | no |

    Ever-managed capacity never runs a sandbox below `sandboxed`. Accelerators are not offered to sandboxes (H46).
19. **Kubernetes mapping (`sandbox-kube`).** A sandbox is a Pod in the environment's namespace (labels
    `one.ever.co/sandbox`), `ever-init` (H58 decision 25) as its first process from an init container, an
    `emptyDir` or a claim for the workspace directory, the pod defaults of H30 decision 6, a default-deny
    NetworkPolicy whose only egress is the cluster's egress proxy (decision 32). Exec and files go through H07's
    in-cluster agent to the same guest API. Mapping to the cluster-side `agent-sandbox` resources (Apache-2.0) is a
    later option (Q-H45-9).

### 3.7 The egress proxy (for every workload)

20. **One process per node:** `ever-one egress`, supervised by the agent and surviving its updates. It serves a
    transparent TCP listener, a DNS resolver and the gateway of decision 28. **Who goes through it:** every sandbox;
    every process whose `Process.egress.mode` is `declared` or `none` or that has `inject[]`; every process of an
    environment whose H30 policy is `allowlist` or that sets `egress_log: true`; functions through H43's guard. A
    proxied workload's network namespace has **no other route**: outbound TCP is redirected to the listener with its
    original destination, DNS goes to the resolver, everything else is dropped (H58 decision 45; the agent sets the
    same rules in a container's namespace).
21. **The caller is identified by where it connects from** (namespace address → workload, pushed by the agent), never
    by anything the workload sends.
22. **The policy** (`EgressPolicy`, compiled per workload by slot `EgressPolicies`; H30's environment policy is the
    ceiling, the workload's own policy narrows it): `default: deny | allow_public`; `allow[] { host (exact, or
    `*.suffix` for whole labels), ports[] (443), protocol: tls | http | tcp }`; `allow_cidrs[]` (public ranges only
    on Ever-managed capacity); `presets[]` shipped as data (`packages`: public language package registries; `git`:
    the Git hosts One integrates as sources; `one`: this installation's API and model gateway); `private: bool`
    (reach environment peers); `inject[]` (decision 26); `log: all | denied`. **Sandbox default: `deny` with no
    preset.** Outbound mail ports (25, 465, 587) are never allowed for sandboxes.
23. **DNS is part of the policy.** The resolver answers only names the policy allows (others: `REFUSED`), remembers
    which addresses it gave for which name to which workload for the record's lifetime (30 s to 1 h: the **pin**),
    and drops answers in private, loopback, link-local or metadata ranges unless an address rule allows them
    (rebinding). A connection to an address that was not pinned for an allowed name is refused: a raw address or a
    name resolved elsewhere reaches nothing.
24. **Per protocol.** `tls` (default): the proxy reads the first handshake message without decrypting; the server
    name must match an allow rule on that port **and** the destination must be pinned for that name; then bytes are
    spliced untouched. No server name, or an encrypted one: refused. `http`: the request's host must match and be
    pinned. `tcp` (databases and other protocols that start in clear): only the pin is checked, which the Network
    tab states. UDP other than DNS (so also HTTP/3), ICMP and raw sockets are dropped; clients fall back to TCP.
25. **What is and is not decrypted.** Traffic is **never decrypted** except to hosts that carry an `inject[]` rule,
    which the user declared. For those the proxy terminates TLS with a **certificate authority made for that one
    workload** at its start (ECDSA P-256, private key in the proxy's memory only), verifies the real server against
    public roots, and speaks HTTP/1.1 and HTTP/2 both ways. The authority's certificate is added to the workload's
    trust store (`ever-init` appends it to the system bundle; `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`,
    `REQUESTS_CA_BUNDLE`, `CURL_CA_BUNDLE`, `GIT_SSL_CAINFO` point at the bundle). A client that pins certificates
    fails closed on such a host; the gateway of decision 28 is the way without interception.
26. **Secret substitution: `inject[] { host, secret (an H09 reference), as: header { name, format } | bearer | basic
    { user } | query { name }, expose: none | placeholder { env }, methods[], paths[], git_refs[] }`.** With `expose:
    none` the proxy adds the credential to every matching request and the code holds nothing. With `placeholder`
    the code gets an opaque token in `env` and the proxy swaps it. The real value is written **only if all hold:**
    (1) the server name equals `host`; (2) the destination is pinned for `host`; (3) the proxy terminated the TLS;
    (4) the HTTP authority equals the server name; (5) the placeholder, if any, sits exactly in the declared place. A
    placeholder seen anywhere else (another header, a body, another host) blocks the request (`403
    egress_placeholder_misuse`) and raises an event. `git_refs[]` makes the proxy read the command list of a Git
    push and refuse any ref outside the list. **Stated limits:** the allowed host receives the real secret and may
    echo it; the proxy redacts it in response headers only.
27. **Secrets at the proxy** are leased by the agent over the link just in time (`egress.lease`, H09 decision 16's
    rule: granted only to a node that runs the workload), held in memory, re-leased after a restart and every 5
    minutes (rotation), never written to disk, logs, events or the workload's namespace.
28. **The credential gateway** (no interception needed). A **connector** (`egc_…`: `name`, `base_url`, how the
    credential is attached, `secret`, `allow { environments[], resources[], sandbox_labels{}, name_prefix }`,
    `methods[]`, `paths[]`, `rate_per_minute`; kinds `api_key`, `bearer`, `basic`, `oauth_client`, `model-gateway`) is
    stored once per workspace. A workload calls `http://egress.ever.internal/c/<connector>/<path>` (the name resolves
    only inside proxied namespaces; the call never leaves the node in clear); the proxy checks the caller's identity
    against `allow` (deny by default), attaches the credential and calls `base_url` over TLS. Kind `model-gateway`
    reaches spec 017's gateway with a workspace key and budget, so agents call models without holding a key.
29. **Log.** One record per connection, allowed or denied: time, workload, host, address, port, protocol, verdict,
    rule, bytes each way, duration, the ids of grants used (never a value), and for decrypted hosts the method and
    the path without its query. Records go to H16's log store as source `egress` (a 4 MiB ring on the node while
    the link is down); series `egress_connections_total{verdict}`, `egress_bytes_total`.
30. **Live reload.** A policy, grant or connector change reaches the proxy as `egress.apply` (the node's full table,
    generation-guarded) within 2 s; connections that no longer match are cut. While the proxy is down, proxied
    workloads have no egress (fail closed) and the node reports it.
31. **One enforcement point.** With this spec, H30's `allowlist` is compiled into each workload's policy here (its
    nftables sets remain the backstop for `open-public` and `none`); H44's `network` binding and H43's `declared` mode
    are enforced here, and H44's per-environment fallback does not apply.
32. **On clusters** the proxy is a Deployment in `ever-one-system`; NetworkPolicy makes it the only egress of proxied
    pods, which use it as an **explicit** HTTP proxy (`HTTPS_PROXY`, `HTTP_PROXY`; `CONNECT` with the same server
    name and pin checks; the cluster resolver for proxied pods is the proxy's). A program that ignores proxy settings
    has no egress there, which the documentation says.

### 3.8 Browser sessions

33. **A browser is a sandbox from system template `browser`:** headless Chromium (BSD-3-Clause, operated) and a
    supervisor that keeps one browser process per session. `browsers.create { idle_timeout_s 300, timeout_s ≤ 3,600,
    viewport, profile?, egress }` returns the sandbox id and the **debugging-protocol endpoint**
    `wss://9222-<id>.<sandbox zone>/devtools/browser/<guid>` behind port `auth: token`, which the common automation
    libraries connect to. **Reuse:** any client with the token reconnects until a clock ends it; a paused browser
    resumes with its tabs on microVM hosts; `profile` (a named persistent sandbox) keeps cookies and storage across
    sessions. Default egress for browsers is `allow_public` (private ranges refused), logged. Same meters and quotas
    as sandboxes, plus `sandboxes.browsers`. No evasion of bot checks is offered.

### 3.9 Agent runs, session repositories, tool servers

34. **A run is a sandbox with a job.** `runs.start { repository (an H08 binding or a `rep_…`), base_ref, template
    (`agent`), agent { argv, tool { package, version } }, prompt, model { connector }, egress, max_minutes (60),
    preview: true, keep: pause | destroy }`. Program `sandboxes.run` (H02) owns it: `prepare` (sandbox; clone at
    `base_ref`; branch `ever/run-<id8>`) → `execute` (the agent command as a detached session with a refreshed hold;
    output to H16) → `collect` (commits by the tool, authored as the requesting person, committer "Ever One run";
    `git push` of that branch) → `preview` (H12 `previews.create { ref: branch }`) → `report` (branch, commits,
    preview URL, summary, cost) → `finish` (final checkpoint; `keep`). Cancel, timeout and a spend-cap pause stop the
    session and still report. **The result is a branch and a preview**; redeploying the preview does not re-run.
35. **What the run may touch.** The repository credential is a provider token limited to that repository, held by the
    proxy as an `inject[]` rule on the Git host with `git_refs: [refs/heads/ever/run-<id8>]`; model calls go through
    a `model-gateway` connector with a per-run budget; egress is `packages` + `git` + `one` unless narrowed. No
    project secret, no One API token and no other repository is reachable.
36. **The seam with H52.** H45 owns the run as a mechanism (slot `AgentRuns`: start, status, cancel, events). H52
    owns agents as resources (a stored repository, model, allow-list and triggers), running in a cloned environment,
    the plan-and-approve split and the access model of agents as API users.
37. **Session repositories: a minimal Git service on object storage, in One.** `repos.create { name, init: empty |
    { from, ref } }` gives `https://<api host>/v1/repos/git/<rep id>.git` (smart HTTP; fetch and push; tokens with
    `repos:read|write`, or a run's injected credential). A repository is stored as packs plus one refs object in
    the `storage` contract; a ref update is a conditional overwrite (H34's `If-Match`), so two pushes cannot both
    win. The protocol is spoken by the stock `git` program (GPL-2.0; operated, never linked) run per request as
    `upload-pack` or `receive-pack` in a scratch directory with object checks on, hooks off, a cleared environment
    and limits (push ≤ 100 MiB, repository ≤ 1 GiB, 60 s). Provider **`vcs-ever`** makes a repository selectable as
    an H08 source and emits `source.changed` on push, so H11 builds from it. Unused session repositories expire
    after 30 days. A forge from the catalog (H22), connected through H08, remains the choice for a web UI.
38. **Tool servers for AI agents** are ordinary workloads from system template `tool-server` (a stateless handler
    for the tool protocol's streamable HTTP transport; kind `function` with H43, else `app`; also runnable in a
    sandbox port).
39. **Their authorisation uses One's identity provider.** Route gate `auth: oauth { scopes[] }` (additive to H06
    decision 4): the edge answers an anonymous request `401` with the protected-resource metadata; One (the `mcp`
    plugin's OAuth 2.1 server: dynamic registration, PKCE, resource indicators) signs the person in, shows consent
    for that server and its scopes, and issues a token whose audience is the route's host; the edge verifies it by
    forward-auth (60 s cache) and passes `X-Ever-Subject`, `X-Ever-Workspace` and `X-Ever-Scopes`. Grants are listed
    and revoked per person and per workspace. The server holds no client secret and writes no auth code.

### 3.10 Security

40. **Nothing is inherited.** A sandbox gets only the `env` its create call passes (plain values; H09 decision 26's
    secret-looking check applies); no variable or secret of its environment, no workload identity unless
    `identity.audiences` is set, no One credential, no metadata address (H58 decision 27). Secrets reach it only
    through decisions 26 and 28. Template builds and pool members hold none.
41. **Abuse controls** (Ever-managed capacity; settings elsewhere): per sandbox 50 new connections per second (burst
    100) and 300 distinct destination addresses per minute, beyond which connections are refused and
    `egress.scan_suspected` is raised; a shipped deny list of mining-pool host suffixes and ports, applied above every
    policy; sustained CPU ≥ 90 % for 30 minutes in a workspace of standing `new` raises `sandboxes.abuse_suspected`
    and pauses the sandbox; mail ports closed (decision 22); `public` ports refused for standing `new`; create rates
    by plan and by key. Signals feed H30 decision 15b's quarantine; staff decide.
42. **Audit and threat model.** Audit rows: sandbox create and destroy by a person, port exposure, policy, grant and
    connector changes, run start, repository create and delete, staff actions. Exec and file calls are events on the
    sandbox's timeline, not audit rows. H30's threat model gains **B22** sandbox ↔ internet (the proxy), **B23**
    secrets at the proxy (the five checks, the per-workload authority), **B24** preview hosts of untrusted content,
    **B25** run ↔ repository, **B26** template builds, **B27** the Git service's parser exposure.

### 3.11 Meters and quotas

43. **Meters (to H24), by time.** A running sandbox on Ever-managed capacity bills H58's `MachineVcpuSeconds` (detail
    `sandbox:<template>`; `sandbox-kube` emits the same meter); paused and stopped sandboxes, snapshots, checkpoints
    and templates bill `SnapshotGibHours` only (**idle costs storage, nothing else**); traffic is `EgressBytes` at
    cost from the proxy's and the edge's counters. No fee per creation, per request or per browser session.
    `sandboxes.usage` gives seconds by state per sandbox, template, key, label and day. On BYO targets nothing is added.
44. **Quotas** (`Quotas` slot; Hobby / Pro / Enterprise): `sandboxes.running` 10 / 100 / 2,000; `sandboxes.paused` 20
    / 500 / 20,000; `sandboxes.max_session_seconds` 2,700 / 86,400 / 604,800; `sandboxes.vcpus_each` 4 / 8 / 32;
    `sandboxes.creates_per_minute` 30 / 300 / 3,000; `sandboxes.pools` 0 / 5 / 50; `sandboxes.browsers` 3 / 25 / 250;
    `egress.connectors` 5 / 100 / 1,000; `repos.count` 20 / 500 / 10,000. **Per key:** an H23 scoped token may carry
    `sandbox_limits { max_running, creates_per_minute, name_prefix, templates[] }`; beyond them `429 key_quota`.
45. **Events and series.** Topic `sandboxes:<workspace>` (`id, name, state, template, isolation, key_id, at`). H17
    events `sandbox.expiring`, `sandbox.failed`, `run.finished|failed`, `egress.denied_spike`, `egress.scan_suspected`,
    `egress.placeholder_misuse`, `sandboxes.abuse_suspected`. H16 series `sandbox_create_ms{path,q}`,
    `sandboxes{state}`, `sandbox_pool_ready`, `sandbox_pool_miss_total` and the egress series.

### 3.12 Surfaces (constitution IX)

46. **Actions:** `sandboxes.create|get|list|update|destroy|pause|resume|stop|extend|exec|usage`,
    `sandboxes.sessions.list|attach|kill`, `sandboxes.files.read|write|list|stat|mkdir|rename|remove|watch`,
    `sandboxes.ports.expose|unexpose|list`, `sandboxes.snapshots.create|list|delete`, `sandboxes.fork`,
    `sandboxes.checkpoints.create|list|restore`, `sandboxes.holds.create|release`, `sandboxes.network.get|set`,
    `sandboxes.templates.*`, `sandboxes.pools.*`, `sandboxes.browsers.create|list|destroy`,
    `sandboxes.runs.start|get|list|cancel`; `egress.policy.get|set` (environment or resource), `egress.log`,
    `egress.connectors.list|create|update|delete|test`; `repos.create|get|list|delete`. **REST** under
    `/v1/sandboxes/…`, `/v1/egress/…`, `/v1/repos/…`. **CLI** `ever-one sandbox create|list|show|exec|shell|cp|forward|
    ports|pause|resume|snapshot|fork|checkpoint|restore|network|run|destroy`, `ever-one sandbox templates|pools|
    browsers …`, `ever-one egress policy|log|connectors`, `ever-one repos …`. **MCP** tools for each
    (`destructiveHint` on destroy, restore, `network.set`). **Permissions:** `sandboxes:read`, `sandboxes:write`,
    `sandboxes:exec`, `sandboxes:manage` (templates, pools, public ports); `egress:read`, `egress:write`;
    `repos:read`, `repos:write`.
47. **SDKs:** TypeScript `@ever-one/sandbox`, Python `ever-one-sandbox` (sync and async), then Rust
    `ever-one-sandbox`; one surface (`Sandbox.create | get | get_or_create | list`, `exec`, `files`, `ports`,
    `pause`, `resume`, `snapshot`, `fork`, `checkpoints`, `holds`, `Browser`, `Run`), control calls generated from
    the OpenAPI document, streams written by hand, authentication by API key or by the `sandbox` binding. One
    scenario file runs against all three and against `sandbox-fake`. A create answer may carry `data_url`
    (reserved, Q-H45-1); SDKs use it when present.
48. **Console** (`packages/plugins/sandboxes`, `packages/plugins/egress`): project **Sandboxes** list (state,
    template, isolation, key, age, clocks); a sandbox page with **Overview**, **Terminal** (H18), **Files**
    (browser, upload, download), **Network** (policy editor, live log, grants), **Snapshots** (checkpoints, fork,
    restore) and **Ports**; Templates, Pools, Runs and Browsers pages; environment settings → **Egress** (policy,
    connectors, log); a **Network** tab on every resource page; a Repositories list in project settings.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/plugins/sandboxes` | T4 | new: `p_sandboxes`, actions, programs, pools, runs, quotas, HTTP surface, topic; session kind `sandbox`; fills `Sandboxes`, `AgentRuns`, `EdgeSources` |
| `crates/contracts/sandbox` | T1 | new: `SandboxRuntime`, `SandboxSpec`, states, slots, `conformance` (S1–S10) |
| `crates/plugins/sandbox-machines`, `sandbox-kube`, `sandbox-fake` | T4 | new providers |
| `crates/plugins/egress` | T4 | new: policies, connectors, grants, log queries; fills `EgressPolicies`; compiles node tables |
| `crates/contracts/egress` | T1 | new: `EgressPolicy`, `InjectRule`, `Connector`, presets, slot `EgressPolicies`, `conformance` (E1–E14) |
| `crates/egress-proxy` | T2 | new: listener, resolver, handshake reader, per-workload authority, HTTP/1.1 and HTTP/2 relay, gateway, Git push guard, log; started as `ever-one egress`; `egress-fake` |
| `crates/contracts/deploy` | T1 | `Process.egress`: `mode: none`, `inject[]`, `log` (additive) |
| `crates/contracts/node-proto`, `crates/runner-agent` | T1 / T2 | commands `egress.apply`, `egress.lease`; agent module `egress` (supervision, namespace rules for containers, address table) |
| `crates/plugins/repos`, `vcs-ever` | T4 | new: repositories, the Git endpoint, the provider |
| `crates/contracts/edge`, `edge-caddy`, `edge-fake` | T1 / T4 | route gates `token` and `oauth` |
| `crates/plugins/mcp`, `crates/oauth` | T4 / T2 | the authorisation server issues tokens for third-party resources |
| `crates/k8s-render`, `crates/plugins/kubernetes` | T2 / T4 | sandbox pods, the egress Deployment and NetworkPolicy |
| `sdk/sandbox-ts`, `sdk/sandbox-py`, `sdk/sandbox-rs`; `packages/plugins/sandboxes`, `packages/plugins/egress` | — | SDKs; console |
| `images/sandbox-{base,browser,agent,tool-server}` | — | system template images, built and signed by spec 020's pipeline |

## 5. Surfaces

See decisions 46–48. Lists are keyset-paginated and filter by state, template, key, metadata and label.

## 6. Acceptance criteria

- **A-H45-1** Additive: earlier workload hashes are unchanged; with the three plugins off, boot is green; a workload
  that is not proxied behaves as before.
- **A-H45-2** `sandbox-conformance` S1, S2, S6, S9 and S10 pass on `sandbox-fake`, `sandbox-machines` (both engines)
  and `sandbox-kube`.
- **A-H45-3** A detached session survives its client, `attach` replays the ring, `kill` ends the process group, `wait:
  true` returns the exit code; 64 parallel sessions; output order is exact under a slow reader.
- **A-H45-4** With the link down, idle pauses at 300 s ± 2 s and the session ends at `timeout_s`; a hold defers both
  and expires; each activity kind of decision 5 resets idle (each with a control).
- **A-H45-5** S5: pause keeps a counter in memory and resumes under 1 s (microVM); the container engine stops and
  starts with files; auto-resume runs the waiting call once; an invalid memory snapshot is a cold start, not an error.
- **A-H45-6** S3: a port answers only with its token (header, or query then cookie); `platform` admits members only;
  a request wakes a paused sandbox inside the hold; a token of another sandbox is refused.
- **A-H45-7** S7: checkpoints every 15 active minutes and at pause; restore returns deleted files after one restart
  and can be undone; the newest five are readable, not writable; a host loss loses only what followed the last
  stored checkpoint.
- **A-H45-8** S8: a build is cached by its key and holds no planted secret; a pool claim is ready in ≤ 300 ms p95 over
  200 claims; 50 concurrent claims take 50 distinct members; the pool refills.
- **A-H45-9** `egress-conformance` E1–E6, E12 and E13 pass on `node-sandbox` for a container and a machine, each with
  a passing control.
- **A-H45-10** E7, E8: the secret is substituted only when all five checks hold (one failing case per check); a
  misplaced placeholder blocks the request and raises the event; the secret is absent from the workload's memory,
  files and environment, from the node's disk and from every log (planted value, with a control).
- **A-H45-11** To a host without an `inject[]` rule traffic is byte-identical end to end (a certificate-pinning
  client succeeds); to a host with one, the client sees the per-workload authority and the upstream the credential.
- **A-H45-12** E9–E11: a policy change applies within 2 s and cuts a connection that no longer matches; every
  connection has exactly one log record; with the proxy stopped, proxied workloads have no egress, others are unaffected.
- **A-H45-13** E14: a caller outside `allow` gets `403`; inside, the upstream receives the credential and the
  workload never does; the rate limit holds; kind `model-gateway` spends against the run's budget.
- **A-H45-14** `Process.egress`: `declared` reaches exactly its hosts, `none` nothing; H30's `allowlist` admits
  exactly its entries through this path; a function's call arrives through the same proxy.
- **A-H45-15** Kubernetes: a sandbox pod runs under the required RuntimeClass; its only egress is the proxy; the
  explicit-proxy path passes E1–E6; a process ignoring proxy settings reaches nothing.
- **A-H45-16** An automation client connects to a browser's endpoint, reconnects within the time-to-live and not
  after; a profile keeps a cookie across sessions; without the token the endpoint answers `401`.
- **A-H45-17** A run (scenario 5): the branch has commits authored as the requester; a push to any other ref is
  refused by the proxy (control: the run's branch); the preview answers; no token is in the sandbox; cancel and
  timeout still report.
- **A-H45-18** Repositories: clone, push and fetch with a stock client; of two concurrent pushes to one ref one wins;
  a malformed pack is refused; a push triggers an H11 build through `vcs-ever`; limits hold.
- **A-H45-19** Tool server: an anonymous call gets `401` with metadata; after consent the server receives subject and
  scopes; a token for another host is refused; revoking the grant ends access within 60 s.
- **A-H45-20** The connection and address-count limits trip and raise their events; the mining list is denied under
  `allow_public`; a `new` workspace cannot expose a `public` port.
- **A-H45-21** A span exists exactly while a sandbox runs; a paused one accrues storage only; each quota and per-key
  limit refuses with its code.
- **A-H45-22** The three SDKs pass the shared scenario file against `sandbox-fake` and a live node.
- **A-H45-23** `ever-one loadtest`: 1,000 creates at 20 per second with no error; the proxy adds ≤ 1 ms p99 to a
  spliced connection's setup at 2,000 connections per second, with bounded memory.
- **A-H45-24** Every action answers on REST, CLI and MCP; topics carry only allow-listed fields; no action route
  calls an agent fake.

## 8. Not in this spec

Machines, their engines, snapshots and templates as mechanisms (H58); isolation levels (H30); agents as resources,
the operator and agents' API access (H52); functions (H43); bindings other than `sandbox` (H44); static outbound
addresses and private connectivity (H47); edge rules and bot policy (H41); CI runners (H33); accelerators (H46);
sandboxes on Windows or macOS (H55); browser quick actions (screenshot, PDF) and a live view; public TCP ports.

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H45-1 | The path of exec and file streams | One's relay in v1 (works behind NAT, one audit point). A direct `data_url` on nodes with public ingress is reserved in the API and SDKs. |
| Q-H45-2 | Where preview hosts of untrusted content live | A dedicated zone setting; on the hosted installation a separate registrable domain; without one, the non-production zone with `token` auth. |
| Q-H45-3 | How much TLS is decrypted | None, except hosts the user gave an `inject[]` rule, with a per-workload authority; the gateway covers clients that pin. |
| Q-H45-4 | Default clocks | Idle 300 s → pause; paused 1 h → stopped; session 600 s; ephemeral deleted after 24 h unused. |
| Q-H45-5 | Allocated or active CPU in billing | Allocated vCPU time while running (time-only billing); a short default idle time keeps idle cost at storage. |
| Q-H45-6 | Session repositories: built in, or a forge from the catalog | Built in and minimal (no web UI); a catalog forge through H08 for teams that want one. |
| Q-H45-7 | A wire-compatible surface for an existing sandbox SDK | None; One's own API and three SDKs. |
| Q-H45-8 | The agent machines of specs 014–016 as a sandbox template | Not in v1; the model relay and export-before-destroy map onto decisions 28 and 15. |
| Q-H45-9 | Cluster-side sandbox resources or plain pods | Plain pods in v1. |
| Q-H45-10 | Sandboxes with accelerators | None; inference is H46's. |
| Q-H45-11 | Egress logging in open (unproxied) environments | Off; `egress_log: true` routes them through the proxy. |
| Q-H45-12 | The contents of the presets and of the mining deny list | Data files in `crates/contracts/egress`, updated with releases; a workspace may not widen `one`. |
| Q-H45-13 | Public ports of new accounts | Refused on Ever-managed capacity; token or sign-in only. |

## 10. Constitution check

I (three plugins; `sandbox` and `egress` are contracts with real providers and a fake) ✓ · II (`rustls`, `rcgen`,
`hickory-proto`, `hyper`, `h2`: MIT, Apache-2.0 or ISC, checked by `cargo deny`; Chromium and `git` are operated in
images, never linked) ✓ · III (secrets by reference, never in a sandbox or on a disk; time-only meters; snapshots and
repositories export as plain archives) ✓ · IV (outbox; streams on the console channel) ✓ · V (A-H45-8, 23) ✓ · VI ✓ ·
VII ✓ · VIII (optional; works on one node with `storage-fs`) ✓ · IX (decision 46) ✓ · XII ✓ · XIII (D-H0; Zero's
`sandbox:` key unchanged) ✓.

## 11. Additions to other specs

**H01:** `Process.egress` gains `mode: none`, `inject[]`, `log`. **H04, H05:** commands `egress.apply`, `egress.lease`;
the agent supervises `ever-one egress` and sets redirect rules in proxied containers' namespaces. **H06:** route gates
`token` and `oauth`; setting `ONE_EDGE_SANDBOX_ZONE` with its wildcard certificate. **H07:** sandbox pods; the egress
Deployment and NetworkPolicy; proxy settings for proxied pods. **H08:** provider `vcs-ever`. **H09:** `egress.lease`; a
secret named by `inject[]` is never also delivered as a variable. **H12:** `previews.create` accepts a run's branch.
**H16, H17:** log source `egress`; decision 45's series and events. **H18:** session kind `sandbox`; file operations on
a sandbox's root. **H23:** `sandbox_limits` on scoped tokens; decision 46's permissions. **H24:** decision 44's quotas.
**H30:** `allowlist` compiles into proxy policies; boundaries B22–B27; decision 41's abuse signals. **H36:** a Python
client; the sandbox SDKs join the SDK release. **H43, H44:** the guard hands outbound calls to the proxy; the
`network` binding and `inject[]` are enforced here; binding kind `sandbox`. **H52:** consumes `AgentRuns`. **H58:**
owner `sandbox`; socket paths `/v1/checkpoints`, `/v1/policy/network`. **Spec 017:** connector kind `model-gateway`.
**`mcp` plugin:** its authorisation server issues tokens for third-party resources.
