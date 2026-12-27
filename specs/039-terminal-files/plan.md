# Plan H18: terminal and files

Spec: [spec.md](spec.md). Constitution check: spec §8.

## 1. Data model (`p_console`, owned by `console`)

```sql
ALTER TABLE p_console.sessions
  ADD COLUMN kind TEXT NOT NULL DEFAULT 'program',
  ADD COLUMN resource_id TEXT, ADD COLUMN environment_id TEXT, ADD COLUMN target_id TEXT,
  ADD COLUMN server_id TEXT, ADD COLUMN process_key TEXT,
  ADD COLUMN command TEXT[],                -- argv, ≤ 1 KiB in total, never env values
  ADD COLUMN tty BOOLEAN NOT NULL DEFAULT true,
  ADD COLUMN reason TEXT,
  ADD COLUMN recording TEXT NOT NULL DEFAULT 'off' CHECK (recording IN ('off','output','output+input')),
  ADD COLUMN bytes_in BIGINT NOT NULL DEFAULT 0, ADD COLUMN bytes_out BIGINT NOT NULL DEFAULT 0,
  ADD COLUMN exit_code INT, ADD COLUMN writers TEXT[] NOT NULL DEFAULT '{}';
-- project_id / project_slug become nullable for kinds without a project (host): expand-only ALTER … DROP NOT NULL
CREATE INDEX sessions_resource ON p_console.sessions (resource_id, created_at DESC) WHERE resource_id IS NOT NULL;

CREATE TABLE p_console.policies (
  workspace_id TEXT NOT NULL, environment_key TEXT NOT NULL,   -- 'kind:production' | 'env:<env id>' | '*'
  recording TEXT NOT NULL DEFAULT 'off', require_reason BOOLEAN NOT NULL DEFAULT false,
  max_hours INT NOT NULL DEFAULT 8 CHECK (max_hours BETWEEN 1 AND 24), retention_days INT NOT NULL DEFAULT 30,
  updated_by TEXT, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (workspace_id, environment_key));
CREATE TABLE p_console.recording_keys (workspace_id TEXT PRIMARY KEY, recipient TEXT NOT NULL,
  identity_ref TEXT NOT NULL,              -- secrets-ever reference to the sealed age identity
  created_at TIMESTAMPTZ NOT NULL DEFAULT now());
CREATE TABLE p_console.recordings (session_id TEXT PRIMARY KEY REFERENCES p_console.sessions(id),
  workspace_id TEXT NOT NULL, object_key TEXT NOT NULL, parts INT NOT NULL DEFAULT 0, bytes BIGINT NOT NULL DEFAULT 0,
  complete BOOLEAN NOT NULL DEFAULT false, delete_after TIMESTAMPTZ NOT NULL, deleted_at TIMESTAMPTZ);
CREATE TABLE p_console.uploads (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL,
  volume TEXT NOT NULL, path TEXT NOT NULL, size BIGINT NOT NULL, sha256 TEXT NOT NULL, received BIGINT NOT NULL
  DEFAULT 0, created_by TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL);   -- staging lives on the node, not here
ALTER TABLE p_compute.servers ADD COLUMN host_shell_enabled BOOLEAN NOT NULL DEFAULT false;   -- compute plugin
```

## 2. Contracts

- `crates/contracts/terminal`: `pub trait SessionBackend { fn kind(&self) -> &'static str; fn single_writer(&self) ->
  bool; async fn open(&self, open: &Open) -> Result<Rendezvous, TerminalError>; async fn close(&self, id) }`;
  `Open { session_id, workspace, principal, subject (resource/process/server/vm), mode, command, tty, cols, rows }`;
  `Rendezvous::AgentDialsIn { token_hash }` | `Rendezvous::Local(SessionIo)` (bounded duplex for in-process backends,
  e.g. the API-server exec stream); `TerminalError::{Unsupported, Unreachable, Denied, NotFound}`.
- `crates/contracts/deploy::workload_target`: `ExecRequest { process_key, mode, command, tty, size, rendezvous }`.
- `crates/contracts/node-proto`: `exec.open { session, token, scope, mode, container?, command, tty, cols, rows }`,
  `exec.close`, `tcp.open { session, token, container, port }`, `files.{list,stat,read,write_chunk,commit,mkdir,rename,
  chmod,delete,search}` each with `{ session_or_op_id, principal, volume|path_root, path, … }`.

## 3. Flows

**Open a terminal:** `POST /v1/console/sessions { kind, resource, process_key?, mode, reason? }` → access checks
(permission, environment protection, reason, quota `console.terminals`, H23 approval if a rule exists) → row + audit +
outbox `terminal.session_opened` (allow-listed) → backend `open` → for `AgentDialsIn`, the agent receives `exec.open`
over the link and dials `GET /rt/console/{id}` with `Authorization: Bearer <token>` → relay pairs browser(s) and agent →
frames flow; the relay tees output (and input if chosen) to the recorder task.

**Recorder:** bounded channel from the relay (1,024 frames); asciicast encoder → zstd stream → age stream → 5 MiB
multipart uploads through `Storages::pick(MANIFEST.storage = ["console-recordings/"])`; on a full channel the recorder
marks the recording `incomplete` and the session continues (never blocks the terminal).

**Access re-check:** the reaper (exists, minutely) also re-evaluates each live session's principal and ends sessions
whose permission, membership or resource disappeared.

**Files:** `GET /v1/console/files/{resource}/{volume}/list?path=` etc. → `node-proto files.*` → agent starts or reuses
the `ever-fs` helper (`docker run --rm --network none --read-only -v <vol>:/v[:ro] ghcr.io/ever-co/ever-debug@<digest>
ever-fs serve`), speaks length-prefixed MessagePack over the helper's stdio; uploads stage chunks under
`/var/lib/ever-one/uploads/<id>` on the node, commit = rename into the volume after sha256 check; downloads stream back
over the link (bounded, back-pressured) to the HTTP response.

**Forward:** `POST /v1/console/forwards` → session `kind=forward` → CLI dials `/rt/console/{id}`; agent dials too after
`tcp.open`; frames `{ kind: "data", stream, data }`, `{ kind: "open", stream }`, `{ kind: "close", stream }`.

## 4. Programs and schedules

| Program / schedule | Steps |
|---|---|
| program `console.debug` (per debug session) | `create_container` (idempotency key = session id) → `wait_running` → `rendezvous` → (session ends) → `remove_container`; compensation removes the container on cancel or failure |
| schedule `console.reaper` (exists, minutely) | idle/max lifetimes for every kind; access re-check; forward limits |
| schedule `console.recordings.prune` (daily) | delete objects past `delete_after`; audit each deletion |
| schedule `console.uploads.prune` (hourly) | expire stale upload ids; tell the agent to remove staging |

## 5. HTTP surface

`POST /v1/console/sessions` (kinds), `GET /v1/console/sessions?resource=`, `POST /v1/console/sessions/{id}/end`,
`POST /v1/console/sessions/{id}/writers` (grant write), `GET|PUT /v1/console/policies`,
`GET /v1/console/recordings`, `GET /v1/console/recordings/{session}/play` (streamed), `DELETE …/recordings/{session}`,
`/v1/console/files/{resource}/{volume}/{list,stat,read,write,mkdir,rename,chmod,delete,search,download}`,
`POST /v1/console/uploads` + `PUT /v1/console/uploads/{id}?offset=` + `POST /v1/console/uploads/{id}/commit`,
`POST /v1/console/exec` (non-interactive), `POST /v1/console/forwards`, `PUT /v1/compute/servers/{id}/host-shell`
(compute). WS `/rt/console/{id}` for every kind.

## 6. Frontend

`packages/plugins/console`: Terminal tab (replica picker, mode switch shell/attach/debug, reason dialog on protected
environments, presence, find (R67), copy, the phone key bar from H25), Files tab (tree + list, CodeMirror editor
through the kit `CodeEditor`, conflict dialog, drag-and-drop resumable upload with progress, multi-select download),
server page "Host shell" (toggle + open), Team → Console policies (recording per environment kind, retention), Recordings
list with the asciinema player (lazy chunk).

## 7. Tests

Unit: shell selection, command allow-list for `db shell`, path normalisation in `ever-fs` (property tests plus escape
fixtures), asciicast encoder. Integration (real Postgres): permission matrix, quotas, reaper re-checks, policies,
recordings metadata. Sandbox: Docker and Podman `node-sandbox` (exec, attach, debug, host, files, forward, killed relay
during recording), `kube-sandbox` (pod exec, ephemeral containers, port-forward), three-replica rendezvous test. CLI
e2e: `shell` over a pseudo-TTY harness, `exec` exit codes, `cp` resume, `db shell` with H14's fake engine.

## 8. Phases

1. Contract, session kinds, rendezvous, `exec`/`attach` on nodes, permissions and protected environments (A-H18-1…6).
2. `debug`, `pod`, `host` (A-H18-8), H31's seam check (A-H18-13).
3. Files with `ever-fs`, uploads, downloads (A-H18-9, 10).
4. Forwarding and CLI (`shell`, `exec`, `attach`, `ssh`, `cp`, `forward`, `db shell`) (A-H18-11, 12).
5. Audit completeness, recording and playback (A-H18-7).
6. Console tabs, policies page, MCP tools, docs (`docs/platform/terminal.md`, `files.md`) (A-H18-14).
