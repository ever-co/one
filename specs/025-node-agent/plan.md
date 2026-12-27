# Plan H04: the node agent

Spec: [spec.md](spec.md).

## 1. Crates

| Crate | Change |
|---|---|
| `crates/contracts/node-proto` (new, T1) | frame types (`Hello` with the advertised command set, `Command`, `Result`, `Event`, `LogBatch`, `MetricBatch`, `Ping`; tag `Pty` reserved, never sent), command enums per spec decision 13 (open for additive groups), the `Task` states of decision 13a, version negotiation, the `NodeCommands` dispatcher slot; `serde` + MessagePack (`rmp-serde`, MIT) on the wire, JSON in tests |
| `crates/runner-agent` | `connect` gains `link` (tokio-tungstenite client with mTLS via rustls), `doctor`, `facts`, `probes`, `tasks` (journal), `desired` (local state file), `update`, `uninstall`, console session dial-in on `exec.open`; the job runner stays as is |
| `crates/plugins/compute` | `servers.bootstrap` program (H02), SSH client (`russh`), host-key pinning, sealed SSH keys (two slots), node CA issuance, `/v1/compute/link` WebSocket endpoint, the dispatcher (fills `NodeCommands`; routes across replicas, plan §4a), probe debouncing, labels, roles and groups, update waves |
| `deploy/docker/agent` | agent image (non-root except where the engine socket requires the `docker` group), multi-arch |
| `tools/node-sandbox` | sandbox images (Debian, Ubuntu, Alma, aarch64) with sshd + systemd for CI |

## 2. Data

```sql
ALTER TABLE p_compute.servers
  ADD COLUMN labels JSONB NOT NULL DEFAULT '{}',
  ADD COLUMN ssh JSONB,                 -- {host, port, user, jump, host_key_fingerprint}
  ADD COLUMN ssh_key_sealed TEXT,       -- sealed_columns entry
  ADD COLUMN cert_serial TEXT, ADD COLUMN cert_not_after TIMESTAMPTZ,
  ADD COLUMN ssh_key_next_sealed TEXT,  -- second slot during rotation (spec 5a)
  ADD COLUMN roles TEXT[] NOT NULL DEFAULT '{run}', ADD COLUMN revoked_at TIMESTAMPTZ,
  ADD COLUMN agent_version TEXT, ADD COLUMN agent_channel TEXT NOT NULL DEFAULT 'stable'
    CHECK (agent_channel IN ('stable','beta','edge')),
  ADD COLUMN agent_pin TEXT, ADD COLUMN link_mode TEXT;   -- ws | long-poll | offline
-- kind gains 'cluster-agent' (H07 widens the kind check)
CREATE TABLE p_compute.links (server_id TEXT PRIMARY KEY, replica_id TEXT NOT NULL, connected_at TIMESTAMPTZ NOT NULL);
CREATE TABLE p_compute.node_commands (id TEXT PRIMARY KEY, server_id TEXT NOT NULL, idempotency_key TEXT NOT NULL,
  command JSONB NOT NULL, result JSONB, status TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (server_id, idempotency_key));   -- payloads never hold secret values (references only)
CREATE TABLE p_compute.host_findings (server_id TEXT, probe TEXT, status TEXT, readings INT, first_at TIMESTAMPTZ,
  last_at TIMESTAMPTZ, detail JSONB, PRIMARY KEY (server_id, probe));
CREATE TABLE p_compute.server_groups (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, name TEXT NOT NULL,
  selector JSONB NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_compute.node_ca (id TEXT PRIMARY KEY, cert_pem TEXT NOT NULL, key_sealed TEXT NOT NULL,
  not_after TIMESTAMPTZ NOT NULL, active BOOLEAN NOT NULL);
CREATE TABLE p_compute.agent_rollouts (id TEXT PRIMARY KEY, version TEXT NOT NULL, channel TEXT NOT NULL,
  wave INT NOT NULL, status TEXT NOT NULL, started_at TIMESTAMPTZ, halted_reason TEXT);
```

## 3. Bootstrap program steps

`connect` (russh, 20 s timeout, host key compare/pin) → `validate` (upload nothing; run read-only probes: `uname`,
`/etc/os-release`, `stat -fc %T /sys/fs/cgroup`, `df`, `ss -ltn`, `timedatectl`/`chronyc`, `docker version`) →
`confirm` (NeedsHuman when warnings) → `install_engine` (idempotent script embedded in the binary, checksummed) →
`install_agent` (pull the signed agent image or binary, verify signature, start with the enrollment token) →
`wait_enrolled` (heartbeat with the server id; timeout 5 min) → `remove_key` (generated keys, spec 5a) → `disconnect`.
Every remote command is a `&'static str` from a table in the binary (a test asserts no `format!` reaches the SSH
exec call); arguments go on stdin or into files copied over SFTP. Every remote command is logged (without secrets) to
the program events for the console. H30 adds the step `install_runtime` (sandboxed runtime) after `install_engine`.

## 4. Link endpoint deployment

On the Ever fleet, TLS ends at Cloudflare; the link therefore authenticates with the **server token + a signed
challenge from the node key** inside the WebSocket handshake (the certificate is presented as data and verified
against the node CA), so it works behind an edge that does not forward client certificates. Self-hosted installs that
terminate TLS in One can use native mTLS. Both paths are tested.

## 4a. Commands across replicas (spec 12a)

On link up: `INSERT … ON CONFLICT (server_id) DO UPDATE SET replica_id = $me` into `p_compute.links`; on clean close
or replica shutdown: delete own rows. Dispatch: `NodeCommands::send(server, cmd, key)` inserts `node_commands` (unique
per key, so a retried program step re-reads the same row) and `NOTIFY one_node_cmd_<replica>` for the holder; the
holder sends it on the link, writes `result`, and `NOTIFY`s the caller's channel. A holder whose `one_replica`
heartbeat is older than 30 s is treated as gone; rows for it are taken over by the replica that gets the reconnect.
The link pings every 5 s when idle (spec decision 9); the server side closes a link silent for 15 s.

## 5. Phases

1. `node-proto` + link + fallback + facts + 5 s liveness (A-H04-5, 6, 12, 16).
2. Bootstrap program + validation + keys (two slots, removal) + pinning + frozen commands (A-H04-2, 3, 4, 14, 19).
3. Node CA + identity facts + revocation + command authorisation + secret handling (A-H04-8, 9, 20).
4. Offline reconcile, tasks, probes, self-update waves (three channels), uninstall (A-H04-7, 10, 11, 17, 18).
5. Dispatcher across replicas; NAT sandbox (A-H04-13, 15).
6. Console (Add server wizard with both paths, validation report, server detail with link mode, facts, findings,
   labels, roles, groups, agent version) + docs (`docs/platform/compute.md` "Servers").
