# Spec 016: Agent runtime v0 — `ever-instance-agent` with all four adapters

**Parents:**
- [`instance-agent-spec.md`](../ever-one-platform/specs/instance-agent-spec.md) (IA) — all of it; this spec says which
  parts v0 builds, how, and what it leaves to spec 018 and the agent runtime v1;
- [`provisioning-spec.md`](../ever-one-platform/specs/provisioning-spec.md) (PS) §4.4 (users, units), §5 (enroll.toml,
  `deliver_enrollment`), §5.4 (`:issue-identity`), §8.1 (layout);
- [`inference-gateway-spec.md`](../ever-one-platform/specs/inference-gateway-spec.md) (IG) §3.1 (relay headers, token);
- Ever Ops, the controller: it owns the agent repositories, the action kinds, the evals and the release bundles;
- [spec 014](../014-ever-one-platform-api/spec.md) (`instance-proto`, the Runtime API contract) and
  [spec 015](../015-agent-machines-v0/spec.md) (the image, the backends, §2.10 #12: the re-enroll hardening, decision 5
  here);
- constitution I (a fake beside every provider), II, VI–VIII, XII.

---

## 1. What this adds

| Piece | Where |
|---|---|
| The runtime binary `ever-instance-agent`: `enroll`, `run`, `harness-shim`, `hook`, `mcp-serve`, `attach`, `watch`, `status`, `doctor`, `selftest` | `crates/instance-agent` (T2, new) |
| Enrollment with the re-enroll hardening (the enrollment file lives in a root-only directory and is never group- or world-readable) | `instance-agent::enroll`; image, cloud-init, Proxmox delivery paths |
| The link (mTLS WebSocket, `ever-instance.v1`), the SQLite outbox, meter spool and diary | `instance-agent::{link, store, meter, diary}` |
| The task loop: task and instance state machines, slots, retries, loop detection, timers, the §7.4 gate classifier | `instance-agent::{supervisor, policy}` |
| Secrets: bao-edge certificate login + KV reads + renewal; the Runtime API lease for `mcp/<server>` items | `instance-agent::secrets` |
| The local model relay (IA §4.4) with usage capture and the hourly budget counter | `instance-agent::relay` |
| The `ever` MCP server (IA §6.6) | `instance-agent::mcp` |
| Operator sessions: tmux, `attach --mode view\|drive\|takeover`, `--release`, recordings, `session.event` | `instance-agent::sessions` |
| The adapter contract (IA §6.1–§6.2) and five adapters: `claude-code` (`cli` and `sdk`), `codex`, `openhands`, `openclaw` (gated), `scripted`; `ever-zero` reserved | `instance-agent::adapters` |
| The SDK driver sidecar `ever-cc-bridge` (Node, `@anthropic-ai/claude-agent-sdk`) | `deploy/docker/agent-base/files/ever-cc-bridge/` |
| Runtime API fakes: controller (enroll with a dev Instance CA, link, meter, uploads, lease, GitHub token, cert renew, action sink), inference gateway (recorded Anthropic / OpenAI streams), bao-edge | `crates/instance-fakes` (T2, new; dev/test only, plus a binary) |
| `instance-proto` 1.1.0: `instance.ready`, `runtime_flags`, the canonical JSON the enrollment signature covers | `crates/contracts/instance-proto` |
| A container e2e per adapter with recorded model responses | `deploy/docker/instance-e2e/`, `.github/workflows/instance-agent-e2e.yml` |

---

## 2. Decisions

### 2.1 Where the code lives

1. **A T2 crate, not a plugin.** IA B1 builds the binary "from the plugin crate `crates/plugins/agent-runtime`".
   The binary is never loaded into the plugin host and shares nothing with the server but `instance-proto`; putting
   it in the plugin crate would drag SQLite, WebSocket client and process-control dependencies into the server
   build. So the binary is **`crates/instance-agent`** (package `ever-one-instance-agent`, `[[bin]]
   ever-instance-agent`), a T2 crate beside `crates/runner-agent` (the precedent: the machine-side agent of the
   runner relay). It depends on T0/T1 only (`instance-proto`, `core`). The `agent-runtime` plugin keeps the release
   channel (`GET /v1/runtime-releases`) and gains nothing else in v0. IA §2's process model, CLI and unit
   definitions apply unchanged.
2. **The fakes are their own crate.** IA §13.2 puts `fake_controller` in `crates/test-utils`; that crate is T0
   (third-party deps only) and cannot depend on `instance-proto`. **`crates/instance-fakes`** (T2, like
   `provisioner-mocks`) holds the fake controller, the fake inference gateway and the fake bao-edge as a library
   (tests) and a binary `ever-one-instance-fakes` (the container e2e). Constitution I's "a fake beside every
   provider" for the Runtime API.
3. **`:issue-identity` is spec 018's.** PS §7.3 P7 couples it to the Tailscale key, the OpenBao role and
   `machine.ready` (device online, bao-edge saw the login). v0 does not build those, so the provisioner's
   `:issue-identity` keeps answering `501` in v0 (**spec 018** builds it), and the conformance case
   `lifecycle.machine_create_run_destroy` keeps its skip. The fake controller signs CSRs with a development
   Instance CA (the shape of the real exchange, PS §5.4), which is what the runtime needs to be proven.

### 2.2 Enrollment (IA §3; spec 015 §2.10 #12)

4. **The flow is IA §3.2–§3.3 exactly**: read the enrollment file; generate a **P-256** key in memory and write it
   only to the identity directory (`/run/ever-instance-agent/tls/key.pem`, 0600, tmpfs in the image); CSR with CN
   `ins_<id>` and URI SAN `spiffe://one.ever.co/instance/<id>`; `host_facts` from the image and the machine;
   `POST {platform_url}/v1/instance/enroll`; on `200` verify `Ever-Signature` (Ed25519, decision 7) with the
   controller's enrollment key baked into the image (`/etc/ever-instance-agent/trust/enrollment-response.pub`, PS §4.3);
   write `cert.pem`, `ca.pem`, render `config.toml` (0640) from the response, hand `egress_policy` to
   `/run/ever-instance-agent/egress-policy.json`, then delete the enrollment file. `401 enrollment_refused` maps
   each reason code to an exit status and a log line; `token_invalid` also deletes the file (the token is dead).
   Bringing tailscaled up (`tailscale up --auth-key`) runs only when the response carries a key and
   `tailscale` exists (VM guests); the volume unlock is the root `unlock` oneshot, whose key spec 018 writes.
5. **Re-enroll hardening.** The enrollment file moves into a directory of its own:
   **`/etc/ever-instance-agent/enroll/enroll.toml`**, the directory `0700 root:root` (created by the image, checked
   by goss). Every VM writer uses it — cloud-init (`write_files`, 0600) and the Proxmox guest agent's `file-write`
   (whose files may be 0644: the directory keeps them unreadable to every other user). On a VM the enroller (root)
   opens the file with `O_NOFOLLOW` and checks the open descriptor (`fstat`): a regular file owned by uid 0, not
   group- or world-writable, in a directory owned by uid 0 with no group or other bits; a file left readable is
   narrowed to 0600 before it is read; anything else is refused with exit 78 and the log line
   `enroll.material_exposed` (there is no link before enrollment to carry an alert). **Pods** (`run --init`,
   IA §11.7) read a Kubernetes Secret mounted read-only as a directory: the enroller resolves the file only inside
   the mount (no symlink leaves it), accepts `0400`/`0440` owned by root or the pod's uid (the `fsGroup` case),
   and never chmods or deletes it (PS §3.8 deletes the Secret after `machine.identity_issued`); the pod's single
   uid is the boundary there (IA §11.7). The contract constant `ENROLL_TOML_PATH` (provisioner contract), the
   cloud-init document, the Proxmox `deliver_enrollment`, the image (`60-ever-binaries.sh`, goss,
   `ever-agent-enroll.service`) change together. IA §2.3/§11.4/§11.7 and PS §3.8/§5.1/§5.3/§8.1
   (`specs/ever-one-platform/`) name the file directly under `/etc/ever-instance-agent/`; this spec's path is the one in
   use. **Late delivery.** The guest agent delivers after boot (first time and on `:rejoin`), so the image adds
   `ever-agent-enroll.path` (`PathExists=` the file) to start the oneshot; and because a guest-agent write is not
   atomic, the enroller waits until the file's size and mtime are stable for 2 s and retries a parse failure for up to
   60 s before it gives up.
6. **Re-enroll** (an operator's `enroll --token-file <f>` / `--token-stdin`, or the `:rejoin` delivery of a fresh
   enrollment file) uses the same code path; a token is never an `argv` value (IA §2.2's `--token <t>` becomes
   these two flags), and a `--token-file` gets the same owner and mode checks as the enrollment file.
7. **The signature covers canonical JSON**: the runtime parses the raw body into a JSON value and verifies the
   signature over that value's canonical form — object keys sorted by their UTF-8 bytes, no insignificant
   whitespace, integers as written (this contract's own canonical form, not RFC 8785; floats are never signed) — so
   an added field or an explicit `null` changes nothing but what was actually sent. `instance-proto` gains
   `canonical_json(&Value) -> String` so controller and runtime sign and verify the same bytes. The same key and
   form sign `config.update` (decision 11a).

### 2.3 The link and the task loop (IA §7–§9)

8. **The link** is IA §7.1: `tokio-tungstenite` over `rustls` with the instance certificate (client auth) and the
   `ca_chain` from enrollment as the only trust anchor for the controller's tailnet endpoints; subprotocol
   `ever-instance.v1`; `hello` / `welcome` (clock offset NTP-style); ping 20 s; reconnect with jittered backoff up
   to 60 s; durable up frames are written to the SQLite **outbox** with a monotonic `seq` before they are sent and
   deleted at `uack`; replay from `ack_up_to_seq + 1`; down frames are handled idempotently by `id` (handled ids kept
   7 days) and acked after the state change they cause is committed.
9. **The task state machine is IA §7.2 in full** (every state and transition, `cancelled` terminal, only `working`
   billable); slots `max_parallel_tasks` (default 1); retries with resume (30 s, 120 s, up to
   `max_retries` = 3); loop detection (the same failure fingerprint 3× → `waiting_operator`, `loop_detected`); the
   timers of IA §7.3 (briefing 10 min, idle → back-dated stall, stuck alert, `max_task_minutes`, stop grace 120 s →
   interrupt → kill). Every transition is one SQLite transaction holding the task row, the `task.state` outbox row,
   the meter event and the diary update.
10. **Briefing** prepares `/srv/work/<task_id>/<owner>__<repo>` as a `git worktree` of the mirror in
    `/srv/workspace/<owner>__<repo>` when Ever Ops' workspace step (PS P10) has put one there, else an empty
    repository; network clones and the credential helper are the agent runtime v1's (decision 30). **Who runs what:** the supervisor
    (`ever-agent`) never writes `/srv/work`; briefing's `git` runs through the launcher as uid `agent` (a one-shot
    `ever-harness@<task>-brief` unit on VMs, a child in the pod's single uid), as do the tmux server (decision 29)
    and the rootless Docker the OpenHands and OpenClaw adapters use.
11. **The gate classifier is IA §7.4 in full** — forbidden, production deploys, merges, gated kinds per
    `managed` / `gate_mode` / `[gate]` (waiver required for `provider_decides` / `no_gate`, `deploy_consents` only for
    automated `no_gate`, `trusted_action_kinds` never holding `deploy.*` or `pr.merge` → `policy.config_invalid`),
    `auto_approved` — as a pure function over the release policy and the gate settings, shared by `request_action`,
    the Claude Code `PreToolUse` hook, OpenHands confirmations and OpenClaw tool decisions. An invalid entry of
    `trusted_action_kinds` is ignored (alert `policy.config_invalid`) and the rest of `[gate]` applies.
11a. **`config.update` is verified, then applied by part.** The frame must carry a valid `signature` (decision 7,
    the controller's enrollment-response key); an unsigned or badly signed update is refused whole with the alert
    `policy.config_invalid`. Revocations apply at once — `runtime_flags.openclaw_allowed` turned off stops OpenClaw
    intake and stops a running OpenClaw run at its turn boundary; a narrower `allowed_models` applies to the next
    model call — while `managed`, `gate_mode` and `[gate]` apply at the next task boundary (IA §7.4).
12. **Instance activity** (`ready` / `working` / `waiting`) is derived from the tasks (IA §8) and reported only
    through meter events.
13. **Meter events are IA §9.1–§9.3**: `boot_id` per process start, `seq` from 1, a `state_change` in the same
    transaction as the transition, the first event `recovery`, heartbeats every 60 s while `working` and only if the
    run was active in the window, back-dated stalls never below the last heartbeat, the SQLite `meter_spool`
    (100 000 events / 7 days, heartbeats dropped first, `outbox.pressure` at 50 %), replay in (`boot_id`, `seq`)
    order in batches of ≤ 500 and ≤ 512 KB, deletion up to `acked[boot_id]`, 1–60 s backoff on `429`, rejected
    events counted in the next health frame. The runtime never rounds.
14. **The diary is IA §9.4**: one record per (instance, UTC hour) in SQLite, upserted every 5 min, at every task
    transition and at hour end with a growing `revision`; counts only (no message bodies, no file paths, commit
    subjects redacted); `operator_notes` always `[]`; `tokens_internal` from the relay. **The `summary` is
    deterministic in v0** (built from the record's counts and task titles); the `cheap`-class model summary is
    the agent runtime v1's (decision 30).
15. **Health** frames every 30 s with the IA §10.1 fields the runtime knows; `/metrics` and `/healthz` on
    `127.0.0.1:9469` (the tailnet address is added once the device exists) with the `co_runtime_*` series of IA
    §10.1 that v0 produces (version, state, tasks, adapter health, spool depth, link, clock offset, cert expiry,
    leases, budget ratio, alerts).

### 2.4 Secrets and the relay (IA §4)

16. **bao-edge**: certificate login (`POST /v1/auth/cert/login`, name `instance-<id>`) over mTLS with the instance
    certificate; reads `kv-instances/data/<id>/llm` and `…/relay`; renews at 50 % TTL; logs in again on `403`;
    `revoke-self` at shutdown and on `rotate`; after 10 minutes of failures `secrets.lease_failed` and no new task
    intake. The `volume` item is never read by the supervisor; `archive` (a public
    recipient) is read for exports ([spec 019](../019-export-before-destroy/spec.md) decision 41).
17. **The Runtime API lease** (`POST /v1/instance/secrets/lease {item: "mcp/<server>"}`) is asked only for servers
    the release's `tools/mcp.toml` declares; values live in the supervisor's memory. **No rendered file holds them:**
    every MCP server entry in a rendered runtime config (`mcp.json`, Codex `config.toml`, `openclaw.json`, the
    OpenHands conversation request) starts `ever-instance-agent mcp-exec <server> -- <command…>`, which asks the
    supervisor over `mcp.sock` (bound to the run and the caller's process tree) for that server's values and
    `exec`s the server with them in its environment only — the one place IA §4.1 allows them.
18. **The relay** listens on `127.0.0.1:8787` (IA §4.4): `run_id` from the path, `403 run_unknown` /
    `model_not_allowed`; forwards to `llm_url` with `Authorization: Bearer <llm token>` and the IG §3.1 headers
    (`X-Ever-Instance`, `X-Ever-Task-Id`, `X-Ever-Task-Class`, `X-Ever-Run`, `X-Ever-Runtime`); streams SSE through,
    forcing `stream_options.include_usage` for OpenAI chat streams; reads usage from Anthropic `message_start` /
    `message_delta` and OpenAI final chunks / Responses `response.completed`; `X-Ever-Cost-Micros` feeds the hourly
    counter (`budget.80`, `budget.100`, `on_exhausted`); the gateway's `429 budget_exhausted` is passed through as
    final and treated as `budget.100`. Peer-uid filtering stays the image's nftables rule (IA §4.4 item 1).

### 2.5 Adapters (IA §6)

19. **The contract is IA §6.1–§6.2** as Rust in `instance-agent::adapters` (trait, capabilities, `TaskSpec`,
    events, errors, `Untrusted<T>`), with `RuntimeKind` from `instance-proto`. Every adapter keeps a **compat table**
    (runtime version → protocol mapping) and refuses an unlisted version (`Incompatible`), as IA B6 requires.
20. **Launchers.** A run's harness starts through a `Launcher`: **`systemd`** (VM guests: the supervisor starts
    `ever-harness@<run>.service` with `systemctl start`, allowed by the image's polkit rule; the unit runs
    `ever-instance-agent harness-shim --run <run>`, which spawns the runtime from
    `/run/ever-instance-agent/runs/<run>.json` and relays its stdio over `/run/ever-instance-agent/runs/<run>.sock`)
    or **`direct`** (the runtime as a child process — `run --init` on pods per IA §2.2, containers and tests). The
    shim's 8 MiB buffer and reconnect across a supervisor restart (IA §2.1) are the agent runtime v1's; in v0 a supervisor restart
    stops the run at its next turn and resumes it.
21. **`claude-code`, driver `cli`**: the IA §6.4 command line and stream-json mapping; hooks
    (`SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`, `PreCompact`) call `ever-instance-agent hook <event>`,
    which asks the supervisor over `hook.sock`. The hooks come from the rendered `--settings`. The `PreToolUse` hook
    blocks the tool when it fails (`onFailure: "block"`; the default lets the tool run), and `hook` denies after
    20 s without an answer. `--setting-sources ""` loads no user, project or local settings file, so neither a
    repository nor the agent can switch the hooks off with `disableAllHooks`. No managed settings file ships in v0.
    A consequence: the CLI does not load the repository's `CLAUDE.md` itself;
    the agent reads it as a file. The agent runtime v1 may move the hooks to managed settings and load project
    sources again. `install()` renders `system.md`, `mcp.json` and the skills links under
    `/srv/agent/runtime/claude-code/`.
22. **`claude-code`, driver `sdk`**: `ever-cc-bridge` (Node 26, pinned `@anthropic-ai/claude-agent-sdk`) runs
    `query()` with streaming input and `resume`, registers the SDK's **hooks** (`PreToolUse`, `PostToolUse`, `Stop`,
    `SessionStart`, `PreCompact`) against `hook.sock` — `canUseTool` alone would run only after the permission mode
    and allow rules — and prints the same stream-json events, so the adapter above it is shared (`cli` is
    the default). Its rendered settings carry no command hooks (the bridge's callbacks are the hooks), and the bridge
    denies when `hook.sock` does not answer within 20 s.
23. **`codex`**: the IA §6.5 config and command (`codex exec --json --cd … --model … -`, `exec resume`), `-c`
    overrides for the per-run base URL and the `ever` MCP args; `ResumeOnly` messages; no pre-tool hook (layers 2–3
    and egress carry the weight, as IA says). The sandbox is passed as a flag (`--sandbox`), so a profile in the
    release's fragment cannot outrank it. `config.toml` and `AGENTS.md` are rendered under
    `/srv/agent/runtime/codex` and copied into `CODEX_HOME`, `agent`'s home, before each run.
24. **`openhands`**: the agent-server container (pinned digest from `versions.lock.toml`) under rootless Docker,
    published on `127.0.0.1:3000` with a per-boot session key; a task is a conversation created over REST with the
    brief, the workspace mount, the `ever` MCP config, the LLM base URL at the relay's host-loopback address and
    **confirmation mode on**; events from the conversation WebSocket; confirmations answered by the decision-11
    classifier. Endpoint and event names live in the compat table, taken from the pinned version's API.
    - A confirmation for actions the adapter never saw is refused, for example a reconnect into a conversation that
      was already waiting.
    - The key is kept per boot (`/run/ever-instance-agent/openhands.key`, 0600), so a restarted supervisor keeps its
      container and conversations. A container that refuses the key is replaced.
    - Residual: an accept confirms every action the server holds, so one the loop missed in the middle of a
      batch is confirmed too. A per-action confirmation API would close this gap.
    - Only `mcp.sock` is mounted into the container, at mode 0666; the peer-uid check is the gate. A run without a
      pid (OpenHands, OpenClaw, and a taken-over run's window 2) accepts any `agent`-uid caller that names it; a
      per-run token is the agent runtime v1's.
    - The relay's host-loopback address is reachable from a rootless container only with rootlesskit's host
      loopback enabled, and the image keeps it off. How the container reaches the relay is settled in the
      OpenHands live run (A5-L).
25. **`openclaw` is off unless three things hold.** (a) **Policy flag:** the controller sends
    `runtime_flags.openclaw_allowed = true` (new in `instance-proto` 1.1.0, in the enrollment response and in
    `config.update`; default `false`), which Ever Ops sets only for an engagement whose tenant allows it and a release
    whose registry review passed; (b) the IA §6.7 constraints — a compat-table version ≥ 2026.10.6, rootless Docker
    present (`isolation = vm`), the gateway config of IA §6.7 (loopback bind, random per-boot token, every channel
    off, sandbox `all` on Docker, no agent-to-agent, skills only from the release, providers at the relay); (c) the
    **security probes** — `/healthz` and `/readyz`, `openclaw security audit --json` without critical or high
    findings, `openclaw sandbox explain` showing the sandbox on — before every task, and re-checked by the health
    timer. Any failure: `runtime.unhealthy` and the instance refuses OpenClaw tasks. A task is a Gateway session
    keyed `task:<task_id>` over the WebSocket control protocol.
    - The Gateway is one this adapter started; a process already listening on the port is refused.
    - Its config is rendered under `/srv/agent/runtime/openclaw` with config reload off. The file holds the Gateway's
      token, so it is mode 0640, group `agentsock`: `agent` reads it but cannot write it, and no other user reads
      it.
    - Bootstrap files are skipped (`skipBootstrap`), so nothing is seeded into the client's worktree.
    - Its workspace is the task's worktree, and the Gateway restarts between tasks.
    - The supervisor runs one OpenClaw task at a time (the alias run `openclaw`).
    - Follow-up messages are runs of their own, and the run waits for them. A follow-up the Gateway refuses is not
      waited for. A stop aborts the session's active run and discards queued follow-ups.
    - OpenClaw's memory flush is off, and the brief says its memory files are not kept, until `memory_write` exists
      (agent runtime v1).
26. **`ever-zero`** is a `RuntimeKind` whose adapter answers `Unsupported("ever-zero")` everywhere (IA §6.10); no
    harness ships.
27. **`scripted`** replays event scripts (IA §13.2) and the agent kit's recorded runs
    (`evals/<id>/recordings/<runtime>.jsonl`), for the supervisor's tests and the smoke path.

### 2.6 The `ever` MCP server and sessions (IA §6.6, §12)

28. **`mcp-serve --run <run>`** is a stdio MCP server (JSON-RPC 2.0: `initialize`, `tools/list`, `tools/call`)
    named `ever` with the IA §6.6 tools; it proxies to the supervisor over `mcp.sock` (peer uid checked, the run
    bound to the caller). v0 implements `request_action`, `ask_client`, `ask_operator`, `report_progress`,
    `diary_note`, `get_task` and `task_done`; `memory_write` answers an error naming the agent runtime v1 (it needs the client
    memory repo and gitleaks). The image mounts `/proc` with `hidepid=2` and gid `ever-proc`, a group only the
    supervisor's unit has, so the supervisor can still read a harness's process tree to bind a request to its run.
    The runtime's shared directories carry no setgid bit, because the supervisor's unit refuses one
    (`RestrictSUIDSGID=yes`): `runs/` is 1770 and `tmux/` is 0770, both group `agentsock`.
29. **Sessions are IA §12 phase 1**, with the attach path authenticated.
    - **The tmux server.** One server for uid `agent` on `/run/ever-instance-agent/tmux/agent.sock`. It runs in the
      foreground (`tmux -D`) as a launcher process of its own, and **only `agent` connects to it**.
    - **The attach helper.** The helper runs the tmux client as the server's owner, under the image's rule
      `ever-agent ALL=(agent) NOPASSWD: /usr/bin/tmux -S /run/ever-instance-agent/tmux/agent.sock attach-session *`.
      The grant names both users the helper becomes (`tmux_as`: `agent`; `record_as`: the supervisor's user).
      Under sudo, any other name is refused. Break-glass runs `script` through `sudo -u ever-agent`. `script` gets
      `SHELL=/bin/sh`, because the supervisor's user has no login shell.
      A server owner can make an attached client run a command (`detach-client -E`), so a client running as
      `ever-agent`, or as `ever-ops`, could have been made to run commands as that user. Each run has a session
      `run-<short>`: window 0 runs `watch <run>`, window 1 is a shell in the worktree.
    - **`attach` never runs as `agent`.** The operator rule is
      `operator ALL=(ever-agent) APPARMOR_PROFILE=ever-instance-agent NOPASSWD: /usr/local/bin/ever-instance-agent attach *`
      (sudo puts the helper under the runtime's AppArmor profile, which attaches to no path); break-glass `ever-ops` runs
      the helper directly. Under sudo the helper ignores `--socket`. It checks the grant's target and sockets before
      it uses them.
    - **`attach.sock`.** The helper asks the supervisor over **`attach.sock`**, which accepts peers of uid
      `ever-agent` (the sudo path, recording the sudo user) and `ever-ops`. A harness peer (`agent`, `eval`) may
      only `watch` a running run, because window 0's `watch` and window 2's `takeover-exec` run as `agent`. It sees
      the tool names and summaries of runs on this machine, all of which run as the same `agent` uid, which can read
      every worktree anyway.
    - **Modes.** `attach <run> --mode view|drive|takeover` and `--release [--note]`.
    - **Take-over.** `takeover` stops the run at a turn boundary and keeps the session ref. Once the headless run has
      exited, it opens the interactive harness on window 2 (`takeover-exec` waits on the run's events), with the
      run's environment. The run's relay route and socket binding stay for that harness until the release. The task
      moves to `waiting_operator` (`operator_takeover`, not billed).
    - **Release.** `--release` resumes the run with the note as `RunMessage::Operator` (`Instruction`), which only an
      authenticated attach can send. Like an attach, it is refused on an automated instance without the override.
      It is also refused while the taken-over run is still stopping. An attach to a taken-over run opens window 2
      again. If the override lapses during a take-over, only break-glass or the controller's `resume_task` ends
      the take-over.
    - **Frames.** `session.event` frames: `attached`, `mode_changed`, `detached`, `refused`.
    - **Automated instances.** An automated instance refuses an operator attach (`refused`, `unmanaged`) unless the
      signed `runtime_flags.attach_override` (the controller's incident override, 1.1.0) is on. Break-glass `ever-ops`
      is always allowed and recorded.
    - **Recordings.** The helper runs the client under `script`, as the recording's owner (the supervisor's user), so
      the harness can neither stop nor edit a recording. Under sudo it takes a recording only as a name directly in
      the image's recordings folder (never the folder itself, nor a path below or beside it), and only while that
      folder is at its own path and the recording's two files there are plain files of their own or not there yet:
      `script` follows a link, and the folder is bound from the data volume. The supervisor turns the output into asciicast v2: it
      strips terminal control sequences, redacts whole lines with the IA §2.5 patterns (a secret typed one key at a
      time is still one line) and uploads the result through `POST /v1/instance/uploads`. A line followed within
      2 s by a longer one that starts with it is a redraw in progress (a screen echoing each key by drawing the
      whole input again), so only the longer one is kept. The last 32 MiB are kept. A run that ends finalises its
      sessions, because a dropped helper never says `detached`. The redaction is best effort: a secret drawn
      across rows by cursor moves can still be split. Operators do not type secrets into an agent's session
      (IA §12).

### 2.7 Not in v0 (each a named gap, never faked)

30. **The agent runtime v1**: the git credential helper, `gh` shim and pre-push hook (IA §5; they need Ever Ops'
    `/github/token`), network clones in briefing, `memory_write`, the `cheap`-class diary summary,
    screenshots, release-bundle smoke evals beyond install + verify, self-update / rollback (IA §10.3), the
    harness-shim buffer, the pod sandbox profile end to end (IA §11.7, with the Kubernetes backend), the Fleet node
    (phase 2). **Spec 018**: `:issue-identity` / `:renew-identity` / `:rotate-identity` / `:revoke` in the
    provisioner, the Tailscale device and the OpenBao role, the `unlock` oneshot's volume key. **Spec 017**: the real
    inference gateway (the relay is ready for it). **The image's units that call missing subcommands** —
    `ever-srv-unlock` (`unlock`, with spec 018's volume key) and `ever-egress` (`egress`, the agent runtime v1) — get
    subcommands that exit with a message naming the work that adds them, and the supervisor unit's
    `Requires=srv.mount` keeps the machine from running tasks until the volume can be unlocked; the nftables layer
    (spec 015) stays the enforcing egress control.

### 2.8 Release install (IA §10.2, minimal)

31. On enrollment and on `upgrade_release`, the runtime downloads the bundle (`release.bundle_url`), checks its
    sha256 and the registry's Ed25519 signature **with the image's key only**
    (`/etc/ever-instance-agent/trust/release-signing.pub`; nothing the controller sends can replace it), unpacks the
    `tar.zst` into
    `/srv/agent/releases/<slug>@<version>/`, flips `current`, runs every enabled adapter's `install()` and sends
    **`instance.ready {release, smoke: "skipped", durations}`** (new frame, `instance-proto` 1.1.0). `skipped` means
    no smoke eval ran; `instance-proto` documents that a controller treats it as passed only for eval-mode instances
    and releases that declare no smoke evals, and holds the instance in `enrolling` otherwise. The smoke eval on the
    instance is the agent runtime v1's (`skipped` is honest, XII).

### 2.9 Proof without cloud resources

32. **Unit and integration tests** run against `instance-fakes` (IA §13.1 and the §13.2 scenarios v0 covers:
    1–7, 10, 15–17), on every platform CI uses.
33. **A container e2e per adapter** (`deploy/docker/instance-e2e/`): a Debian container with the binary, the fakes
    and the runtime CLI; the model calls go through the relay to the fake inference gateway, which replays
    **recorded model responses** (Anthropic Messages and OpenAI Responses SSE, checked in under
    `crates/instance-fakes/recordings/`). Real local processes where they install offline-free from npm: **Claude
    Code CLI** and **Claude Agent SDK** (`claude-code` cli and sdk) and **Codex CLI** run for real against the
    recordings, call the `ever` MCP server and finish with `ever.task_done`. **OpenHands** (a multi-GB agent-server
    image) and **OpenClaw** (gateway + Docker sandbox) are driven against protocol fakes of their pinned versions in
    the container, with their adapter mapping golden-tested; their real-process e2e is part of the live
    acceptance (A5-L). The e2e workflow runs on `workflow_dispatch` and nightly.

### 2.10 Names

34. Binary `ever-instance-agent`, users `ever-agent` / `agent` / `operator` / `ever-ops`, the `ever` MCP server,
    `X-Ever-*` headers and `ever-tech.meter.v1` keep their IA names. New: the enrollment directory `/etc/ever-instance-agent/enroll/`, the alert
    `enroll.material_exposed`, the frame `instance.ready`, the field `runtime_flags`, the crates
    `ever-one-instance-agent` and `ever-one-instance-fakes`.

### 2.11 Settled choices

| # | Topic | Choice | Where |
|---|---|---|---|
| 1 | The binary and the plugin crate (IA B1) | its own T2 crate; the plugin keeps the release channel | decision 1 |
| 2 | The owner of `:issue-identity` | spec 018 (with Tailscale, OpenBao, `machine.ready`); the fake controller signs with a dev CA | decision 3 |
| 3 | Re-enroll hardening | a root-only enrollment directory; files never group/world-readable or -writable; refusal is fatal | decision 5 |
| 4 | Key type | P-256 (IA allows Ed25519 or P-256; P-256 works with every TLS stack and OpenBao cert auth) | decision 4 |
| 5 | OpenClaw policy flag | `runtime_flags.openclaw_allowed`, default `false`, plus the probes | decision 25 |
| 6 | Harnesses on pods/containers | `direct` launcher, as IA §2.2 `run --init` | decision 20 |
| 7 | Diary summary | deterministic in v0; model-written in the agent runtime v1 | decision 14 |
| 8 | Smoke eval at `ready` | `smoke: "skipped"` until the agent runtime v1; the controller accepts it only for eval-mode instances and releases without smoke evals | decision 31 |
| 9 | Live per-adapter e2e | a live run on Hetzner / Proxmox, outside this spec (A5-L) | decision 33 |
| 10 | Attach authentication | the helper runs as `ever-agent` via sudo and talks to `attach.sock`, which refuses `agent` | decision 29 |
| 11 | Minimum controller | `instance-proto` 1.1.0 | §3 |

---

## 3. Plugin and crate surface

No new plugin. **`instance-proto` 1.1.0** adds `instance.ready`, `SessionEvent::Refused`, `RuntimeFlags`
(`openclaw_allowed`, `attach_override`; in the enrollment response and `config.update`, all off when absent) and
`canonical_json`. Fields a 1.0 document lacks default safely, but a 1.0 controller cannot parse the new frame and
IA §8 makes `instance.ready` the only way out of `enrolling`: **the v0 runtime requires a 1.1.0 controller**, sends
1.1 frames only after a `welcome` naming ≥ 1.1.0, and otherwise stays connected without them and raises
`runtime.protocol_old`. Ever Ops' Runtime API is built against 1.1.0. The `agent-runtime` plugin's release
channel lists runtime releases when the first signed build exists (the agent runtime v1 publishes them).

---

## 4. Acceptance criteria

| # | Criterion | Proof |
|---|---|---|
| A5-1 | Enrollment against the fake controller: happy path (identity files 0600, `config.toml` rendered, the enrollment file deleted, signature verified over the raw body); `token_invalid`, `binding_mismatch`, `image_mismatch` map to their exits; a bad or missing signature is refused; the material check accepts a 0644 file in a 0700 root directory (narrowed to 0600) and refuses an open directory, a group/world-writable file, a symlink and a foreign owner; a file arriving late (path unit) and written in two steps is read once stable | integration + unit tests |
| A5-2 | Assign → briefing → working → `task_done` → done with the `task.state` frames, meter transitions and heartbeats at 60 s (paused clock), on the `scripted` adapter | integration test |
| A5-3 | The IA §7.4 classifier: every row of the gate table (operated / automated × three modes, waivers, deploy envs and consents, `pr.merge`, `trusted_action_kinds` validation); `config.update` unsigned or badly signed → refused; revocations immediate, gate changes at the next task boundary | unit + integration tests |
| A5-4 | `request_action` executed / queued + `action.result` approve and reject → `review` → `done` / `working`; `ask_client` → `waiting_client` → `task.message` → resume; idle stall back-dated; loop detection; budget 80 % / 100 % both `on_exhausted` modes; pause / resume drain with a run mid-turn (IA §13.2 #10) | integration tests |
| A5-5 | Link loss: frames and meter events buffered, replayed in order after reconnect, duplicates ignored by the fake; meter replay deletes up to `acked`; offline 30 min → `waiting_operator` (`link_lost`); clock skew > 60 s → no new working periods | integration tests (paused clock) |
| A5-6 | Secrets: bao-edge login, KV read, renewal at 50 %, re-login on `403`; the MCP lease only for declared servers and only through `mcp-exec`; a sweep after a run finds no secret in any rendered config, SQLite row, transcript, log line or environment other than an MCP server's own | integration tests + the sweep |
| A5-7 | The relay: run and model allowlist, header injection, SSE pass-through, usage from recorded Anthropic and OpenAI streams, `X-Ever-Cost-Micros`, budget thresholds, `budget_exhausted` | unit + integration tests |
| A5-8 | Sessions: `attach` view / drive / takeover / release produce the `session.event` frames and the takeover state change; a peer of uid `agent` is refused on `attach.sock`; an automated instance refuses an operator unless `attach_override`; `ever-ops` is allowed and recorded; a recording is written as asciicast v2, redacted and uploaded | integration test (tmux in the container) |
| A5-9 | **The adapter contract suite**: for every adapter (`claude-code` cli and sdk, `codex`, `openhands`, `openclaw`) the IA §13.2 #16 scenarios 2, 4, 7 and 10 run against its recorded streams, and each recorded stream maps to its golden `AdapterEvent` sequence; unknown runtime versions are refused; `ever-zero` is `Unsupported` | unit + integration tests |
| A5-10 | OpenClaw stays off without `runtime_flags.openclaw_allowed`, without rootless Docker, or with a failing probe (critical/high audit finding, sandbox off, health down — outputs recorded from the pinned version), stops when the flag is revoked, and runs a task when all hold | integration tests |
| A5-11 | Container e2e: `claude-code` (cli and sdk), `codex` and — where the pinned version runs without external services — `openclaw` run as **real processes** against recorded model responses through the relay, call `ever.task_done`, and the fake controller receives the task states, meter events and a diary record (its received frames, meter events and diary are kept as artefacts of the run); `openhands` runs on its recorded protocol in the container | the container e2e |
| A5-12 | The binary starts as `run` against the fakes and logs `ever-instance-agent: running` with its instance, release and adapters; `doctor --json` and `status --json` print without secrets; certificate renewal at ⅔ and `rotate` run against the fake | integration test |
| A5-L (live) | provisioned → enrolled → ready → a task per adapter on a real machine with the real inference gateway, meter events and diary arriving in Ever Ops | a live run against cloud resources, outside this spec; needs spec 018 (identity, unlock), Ever Ops' Runtime API, spec 017 (gateway) and the agent runtime v1 (egress subcommand) |

---

## 6. Not in this spec

Decision 30's list (the agent runtime v1, spec 018, spec 017), Ever Ops' side of the Runtime API, the agent registry
and bundle packing (Ever Ops), and anything that touches a cloud account, the fleet or the GitOps repository.

---

## 7. Constitution check

| Principle | How this spec meets it |
|---|---|
| I. Everything is a plugin / a fake beside every provider | the runtime is a machine binary, not a host plugin (decision 1); the Runtime API, inference gateway and bao-edge each get a fake (`instance-fakes`) |
| II. Permissive licences | the new crates are Apache-2.0; new third-party crates only MIT/Apache (`cargo deny`); the runtimes are separate programs installed into the image (spec 015 §2.10 #11) |
| III. Addresses, not content | the diary keeps counts, no message bodies or file paths; transcripts stay on the machine until redacted upload |
| VI. Spec first | this spec, approved before its build |
| VII. Done = spec + docs + tests | unit, integration and container e2e tests; README in the crate |
| VIII. Self-hostable | the same binary against any controller implementing `instance-proto` and a self-hosted Ever One |
| XII. Honesty | `smoke: "skipped"`, `memory_write` → error naming the agent runtime v1, `ever-zero` → `Unsupported`, live adapter e2e listed as a live criterion (A5-L) |
