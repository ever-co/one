# Plan 016: how the agent runtime v0 is built

Spec: [spec.md](spec.md).

## 1. Order of work

| Step | Contents | Acceptance |
|---|---|---|
| 1 | `instance-proto` 1.1.0; `crates/instance-agent` (config, enroll + hardening, identity, store, link, supervisor, classifier, meter, diary, health, secrets, relay, `ever` MCP server, `scripted` adapter, launchers); `crates/instance-fakes`; the enrollment-path change in the provisioner contract, cloud-init, the Proxmox delivery and the image | A5-1 … A5-7, A5-12 |
| 2 | `claude-code` (cli, sdk + `ever-cc-bridge`), `codex`, `openhands`, `openclaw` (gated), compat tables, golden fixtures, sessions (tmux, attach, recordings), the container e2e and its workflow | A5-8 … A5-11 |

## 2. Crates and tiers

```text
T1  crates/contracts/instance-proto  1.1.0: Body::InstanceReady, RuntimeFlags (enroll response + config.update),
                                     canonical_json(); openapi/frames-v1.json regenerated
T1  crates/contracts/provisioner     ENROLL_TOML_PATH → /etc/ever-instance-agent/enroll/enroll.toml
T2  crates/instance-agent            ever-one-instance-agent, bin ever-instance-agent
                                     deps: instance-proto, tokio, tokio-tungstenite, rustls/tokio-rustls, rcgen,
                                     x509-parser, ring (Ed25519 verify), sqlx (sqlite), reqwest, hyper/axum (relay,
                                     metrics), serde, toml, clap, tracing, time, ulid, sha2, zstd + tar (bundles),
                                     nix (unix: peer credentials, process groups)
T2  crates/instance-fakes            ever-one-instance-fakes, lib + bin; deps: instance-proto, axum (ws), rcgen,
                                     ring, tokio, serde_json; recordings/ (Anthropic + OpenAI SSE)
```

`instance-agent` and `instance-fakes` never reach the server binary. The server dev-depends on neither.

## 3. Inside the binary

```text
main.rs          clap: run, enroll, harness-shim, hook, mcp-serve, attach, watch, status, doctor, selftest
config.rs        config.toml (IA §2.3), enroll.toml; malformed → exit 78
enroll.rs        decision 4–7: key, CSR, request, signature, files, hardening check
identity.rs      key/cert files, rustls client config, expiry, renewal at ⅔ (cert/renew)
store.rs         SQLite (WAL): tasks, outbox, meter_spool, diary, handled_down, kv; migrations
link.rs          WebSocket client, hello/welcome, ack/uack, replay, reconnect, clock offset
supervisor.rs    the actor: task SM (IA §7.2), slots, timers, retries, loop detection, commands, config.update
policy.rs        the IA §7.4 classifier (pure)
meter.rs         IA §9.1–§9.3: emission rules, spool, replay task
diary.rs         IA §9.4 builder, hourly upserts, deterministic summary
health.rs        health frame, /metrics, /healthz
secrets.rs       bao-edge client + Runtime API lease
relay.rs         IA §4.4 forwarder, usage parsers, budget counter
mcp.rs           the `ever` stdio server + mcp.sock protocol
hooks.rs         `hook <event>` client + hook.sock server (Claude Code)
launcher.rs      systemd (shim + run socket) | direct
adapters/        mod.rs (trait, types, compat), scripted.rs, claude_code.rs, codex.rs, openhands.rs, openclaw.rs
sessions.rs      tmux, attach modes, asciicast recorder, session.event
release.rs       bundle download, sha256 + Ed25519, tar.zst unpack, current flip, install()
redact.rs        IA §2.5 field-name and secret-pattern redaction
```

## 4. Proof

- Unit tests per module (classifier table, meter rules with a paused clock, outbox capacity, usage parsers,
  redaction, compat tables, golden adapter streams).
- Integration tests (`crates/instance-agent/tests/`) against `instance-fakes` in process.
- The container e2e (`deploy/docker/instance-e2e/`): one Debian image with `ever-instance-agent`,
  `ever-one-instance-fakes`, tmux, git, Node 26 and the CLIs from npm at their `versions.lock.toml` pins; a script per
  adapter starts the fakes, enrolls, assigns a task and checks what the fake controller received.
