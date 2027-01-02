# ever-one-instance-agent

The agent runtime — the `ever-instance-agent` binary on every agent machine ([spec 016](../../specs/016-agent-runtime-v0/spec.md),
the [instance-agent spec](../../specs/ever-one-platform/specs/instance-agent-spec.md), IA). It enrolls once, keeps its identity
fresh, takes tasks over the link from the instance's controller (Ever Ops first), drives a runtime adapter, meters every
activity transition, builds the work diary, brokers secrets and model calls, and answers the agent's `ever` tools. It
speaks [`instance-proto`](../contracts/instance-proto) (the Runtime API Ever One owns) ≥ 1.1.0 and nothing else; no
controller, tenant or provider is special (IA B9).

A T2 crate beside `runner-agent` (spec 016 decision 1); [`instance-fakes`](../instance-fakes) is its test double of the
controller, the inference gateway and bao-edge.

## Subcommands

| Command | What |
|---|---|
| `enroll [--token-file f \| --token-stdin] [--pod]` | IA §3 with the re-enroll hardening (decision 5): the enrollment file lives in `/etc/ever-instance-agent/enroll/` (0700 root); a VM's file is opened `O_NOFOLLOW`, checked on the descriptor (root-owned regular file, not group/world-writable, a readable one narrowed to 0600) or refused with exit 78 and `enroll.material_exposed`; a pod's read-only Secret mount is accepted at 0400/0440 and never changed. P-256 key + CSR, `Ever-Signature` verified (Ed25519 over the canonical JSON of the raw body) with the image's key, files written 0600, `config.toml` rendered, the file deleted. Refusals exit 65–69, a bad signature 77. |
| `run [--init] [--launcher direct\|systemd] [--scripted dir]` | The supervisor (below). `--init` enrolls first when there is no configuration (pods). |
| `harness-shim --run <name>` | The `ever-harness@<name>.service` side of the systemd launcher: spawns `runs/<name>.json` as `agent` in its own process group and relays stdio, signals and the exit over `runs/<name>.sock`. |
| `hook <event>` | Claude Code's hooks ask the supervisor over `hook.sock`; `PreToolUse` fails closed. |
| `mcp-serve --run <run>` | The `ever` MCP server (stdio JSON-RPC: `initialize`, `tools/list`, `tools/call`, `ping`), proxied over `mcp.sock`. |
| `mcp-exec <server> -- <cmd…>` | Leases the server's secrets (`mcp/<server>`, only servers the release declares) into that process's environment and `exec`s it: no rendered file ever holds them (decision 17). |
| `status --json`, `doctor --json`, `selftest` | No secrets: identity files by mode, serial and expiry only. |
| `unlock`, `egress` | Exit 69 naming what brings them (spec 018's volume key; the agent runtime v1, decision 30). |

## The supervisor

One actor ([`supervisor`](src/supervisor)) owns the task loop; every state change is **one SQLite transaction**
holding the task row, the `task.state` outbox row, the meter event and the diary record (decision 9).

- **Tasks**: IA §7.2 in full (`queued → briefing → working → waiting_client | waiting_operator → review → done | failed`,
  `cancelled`), slots, retries with resume (30 s, 120 s), loop detection (same fingerprint 3×), briefing as uid `agent`
  through the launcher (a `git worktree` of `/srv/workspace/<owner>__<repo>`, else an empty repository), the timers of
  IA §7.3 (idle → back-dated stall, stuck, time cap, briefing 10 min, stop grace), the offline pause (30 min) and the
  clock guards (> 60 s: no new working periods).
- **The gate**: [`policy`](src/policy.rs) is IA §7.4 as a pure function, shared by `request_action` and the pre-tool
  verdicts; `config.update` must carry a valid signature, revocations apply at once, the gate at the next task.
- **The link** ([`link`](src/link.rs)): mTLS WebSocket `ever-instance.v1`, durable up frames from the outbox (deleted at
  `uack`, replayed after a reconnect), down frames idempotent by id (7 days) and acked after their effect commits;
  `instance.ready` is sent only to a 1.1.0 controller.
- **Meter and diary** ([`meter`](src/meter.rs), [`diary`](src/diary.rs)): IA §9 (`boot_id`, `seq` from 1, `recovery`
  first, heartbeats only while working and active, stalls back-dated never below the last heartbeat, a spool that drops
  heartbeats first, replay in order up to `acked`); one diary record per UTC hour, counts only, deterministic summary.
- **Secrets** ([`secrets`](src/secrets.rs)): bao-edge certificate login, `llm`, `relay` and `archive` (a public
  recipient) reads (never `volume`), renewal at 50 %, re-login on 403, `revoke-self` at shutdown and on `rotate`; the
  Runtime API lease for `mcp/<server>`.
- **The relay** ([`relay`](src/relay.rs)): `127.0.0.1:8787/{anthropic,openai}/r/<run>/…` → the inference gateway over
  mTLS with the `etlp_` token and the `X-Ever-*` headers; model allowlist per run, SSE streamed through, usage read
  from Anthropic and OpenAI streams, `X-Ever-Cost-Micros` into the hourly budget (`budget.80`, `budget.100`,
  `on_exhausted`), the gateway's `budget_exhausted` passed through.
- **Identity** ([`renew`](src/renew.rs)): renewal at ⅔ of the certificate's life and `rotate` with the controller's
  nonce; the HTTP clients are rebuilt, the link picks the certificate up at its next connection.
- **Release install** ([`release`](src/release.rs)): download, sha256, the registry's Ed25519 signature over the hex
  digest **with the image's key only**, unpack (files and directories only, nothing outside), flip `current`, keep two;
  then `install()` and `instance.ready {smoke: "skipped"}`.
- **Health** ([`health`](src/health.rs)): the `health` frame every 30 s, `/metrics` (`co_runtime_*`) and `/healthz` on
  `127.0.0.1:9469`, `READY=1` / `WATCHDOG=1` to systemd while the loop turns.

- **Export and restore** ([`export`](src/export.rs); [spec 019](../../specs/019-export-before-destroy/spec.md)
  decisions 39–49): `export_workspace` packs the export roots, encrypts them to the instance's archive recipient and
  streams the ciphertext into the controller's presigned part URLs, one part in memory at a time;
  `restore_workspace` makes a key that lives in memory only (`prepare`), then downloads, verifies and unpacks a copy
  encrypted to it (`fetch`), moving it into place only once all of it was verified. The packing and unpacking run as
  the harness user (`workspace-pack`, `workspace-unpack`, `workspace-clean`). `command.result` answers both, also
  after a restart.

## Adapters

The contract is [`adapters`](src/adapters/mod.rs) (IA §6.1–§6.2); each adapter keeps a compat table and refuses a
version it has not mapped.

| Adapter | Pinned | How |
|---|---|---|
| `claude-code`, driver `cli` | 2.1.x (image: 2.1.302) | `claude -p --input-format stream-json --output-format stream-json`, a per-run `mcp.json` (`ever` via `mcp-serve`, others via `mcp-exec`), `settings.json` hooks → `hook.sock` (`PreToolUse` allows or denies; fail closed: `onFailure: "block"`, a 20 s deadline), `--setting-sources ""` (no repo or user settings can switch the hooks off); golden: a real 2.1.310 capture |
| `claude-code`, driver `sdk` | Agent SDK 0.3.x | [`ever-cc-bridge`](../../deploy/docker/agent-base/files/ever-cc-bridge): the SDK's `query()` behind the same stdin/stdout protocol, its hooks asking `hook.sock`; golden: a real 0.3.302 capture |
| `codex` | 0.16x (image: 0.163.0) | `codex exec --json --sandbox <mode> … -`, `resume <id> -`, `-c` overrides (relay URL, MCP servers with `default_tools_approval_mode = "approve"`); `config.toml` / `AGENTS.md` rendered under `/srv/agent/runtime/codex`, copied into `CODEX_HOME` before each run; its sandbox is started once before each run, and a machine that refuses it gets no runs (`runtime.unhealthy` says what to install); golden: a real 0.163.0 capture |
| `openhands` | agent-server 1.55.x | REST + the conversation WebSocket; confirmation mode answered by the gate; the container started on loopback with a per-boot key; golden: a conversation in the 1.55.1 event schemas |
| `openclaw` | 2026.10.6+ | off without `runtime_flags.openclaw_allowed`; probes (version, rootless Docker, `security audit`, `sandbox explain`, `/healthz`, `/readyz`) before every task and from the health timer (a failure: `runtime.unhealthy`, the task waits); the Gateway this adapter started (loopback, token, no channel, config reload off, its config read-only for `agent`, sandbox `all`, no agent-to-agent, release skills only, the task worktree as its workspace, one task at a time) over protocol 4 with a signed device connect; session `task:<id>`, follow-ups as runs; golden: a run in the 2026.10.6 `agent` / `chat` event schemas |
| `ever-zero` | — | reserved: `Unsupported` everywhere (IA §6.10) |
| `scripted` | — | event scripts and the agent kit's recordings, through the real `ever` tools |

## Sessions

- **The tmux server.** One server for `agent` (`/run/ever-instance-agent/tmux/agent.sock`), run in the foreground
  (`tmux -D`) as a launcher process of its own. Only `agent` connects to it.
- **Run sessions.** A session `run-<short>` per run: window 0 runs `watch --socket <attach.sock> <run>` and is kept
  with `remain-on-exit`; window 1 is a shell in the worktree. The session closes when its run ends; a taken-over
  run's session stays until the release.
- **Attaching.** `attach <run> --mode view|drive|takeover` asks `attach.sock`. Operators come through the sudo rule
  as `ever-agent`, break-glass as `ever-ops`; a harness uid may only `watch` a running run. The helper checks the
  grant (target, sockets; under sudo it uses the image's sockets whatever `--socket` says).
- **The client and the recording.** The helper runs the tmux client as `agent`, through the image's sudo rule for
  `ever-agent`, so the server can never act as the operator. The client runs under `script`, which records what the
  operator saw as the supervisor's user.
- **Take-over.** `takeover` stops the run at its turn boundary. Window 2 starts the interactive harness, with the
  run's environment, once the run has exited (`takeover-exec`). The task waits for the operator and is not billed.
  `--release [--note]` resumes it.
- **Frames and uploads.** `session.event` frames are sent. Recordings become asciicast v2: control sequences
  stripped, each line redacted whole, zstd-compressed. They are uploaded on detach, or when their run ends.
- **Automated instances.** An automated instance refuses attach and release unless the signed `attach_override` is
  on.

## Tests

```sh
cargo test -p ever-one-instance-agent
```

- unit tests per module (the gate table, canonical signatures, the spool, the diary, usage parsing, the MCP protocol,
  the shim protocol on Linux);
- [`tests/supervisor.rs`](tests/supervisor.rs): the task loop on the `scripted` adapter (A5-2 … A5-5) — its timers run
  300× faster (`Deps::time_scale`), because sqlx's SQLite worker threads defeat tokio's paused clock;
- [`tests/e2e.rs`](tests/e2e.rs): enrollment, the link, meter events, the diary, bao-edge, the MCP lease, the relay and
  rotation against `instance-fakes` over real TLS (A5-1, A5-5 … A5-7, A5-12), and the workspace's export and restore
  with the S3 double of `provisioner-mocks` (A13-8);
- [`tests/contract.rs`](tests/contract.rs): the adapter contract suite (A5-9; IA §13.2 #16) — scenarios 2, 4, 7 (both
  `on_exhausted` modes) and 10 once per fixture set (`claude-code` cli and sdk, `codex`, `openhands`, `openclaw`),
  the loop seeing what each adapter's own mapper makes of its recorded stream
  ([`tests/fixtures`](tests/fixtures), each with its golden test);
- [`tests/adapters.rs`](tests/adapters.rs): the `openhands` and `openclaw` adapters themselves on protocol fakes of
  agent-server 1.55.1 and `OpenClaw` 2026.10.6 (A5-9, A5-10);
- Linux only: [`tests/sessions.rs`](tests/sessions.rs) (tmux, A5-8) and [`tests/runtimes.rs`](tests/runtimes.rs) —
  **real** Claude Code, the Agent SDK and Codex against the fakes, model turns scripted by the fake gateway
  (A5-11). `bash deploy/docker/instance-e2e/run.sh [out]` builds the image with the pinned runtimes and runs them
  all; `out` gets what the controller received.
