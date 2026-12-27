# Spec H18: Terminal and files — shells into containers, pods and nodes; a file browser; port forwarding

**Parents:** [H03](../024-compute-targets/spec.md), [H04](../025-node-agent/spec.md), H07 (pods), H13 (volumes;
"volume browser hooks for H18"), D-H0 ([H01](../022-resource-model/spec.md) §0).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **Session kinds** on the existing console channel: `exec` (a running replica), `attach` (its main process), `debug` (an ephemeral container sharing the target's namespaces), `pod` (Kubernetes), `host` (a node's shell), `forward` (TCP), plus kinds other plugins register (`vm-serial`, H31) | `console` plugin (extended); new contract `crates/contracts/terminal` (`TerminalSessions` slot) |
| **The exec bridge** from the relay to targets | H03 `WorkloadTarget::exec` (adapters), `host` backend in `compute`, agent-side dial-in |
| **File browser** for volumes and declared container paths: list, read, edit, write, upload (resumable), download, rename, mkdir, chmod, delete, search | `console` plugin + `node-proto` `files.*` (H04, extended) + the `ever-fs` helper |
| **Port forwarding** through the CLI, and `db shell` with ephemeral credentials | `console` plugin (`kind=forward`), `node-proto` `tcp.open`, CLI |
| **CLI**: `shell`, `exec`, `attach`, `ssh`, `cp`, `forward`, `db shell` | `crates/server` CLI |
| **Access rules, session audit and recording** | `console` (`p_console.policies`, `p_console.recordings`), `storage` contract, `crates/audit` |

## 2. User scenarios

1. **A shell in a running container (P1).** On `web`'s Terminal tab the user picks replica 2; a shell
   opens (bash when present, else sh) in under 2 s; `ls`, colours and resizing work; closing the tab and coming back
   within the idle window re-attaches with scrollback. *Test:* `node-sandbox`; latency and reattach asserted.
2. **A distroless image (P1).** The image has no shell; the tab offers "Debug container"; the user gets a shell whose
   `ps` shows the app's processes and whose `/proc/1/root` is the app's filesystem. *Test:* a distroless fixture.
3. **A pod (P1).** The same tab on a resource placed on an attached cluster opens `pods/exec`. *Test:* `kube-sandbox`.
4. **The node itself (P2).** An owner enables host shell on a BYO server and opens a root shell from the server page or
   with `ever-one ssh fra-1`; the session is audited and, by policy, recorded. *Test:* sandbox; audit row; recording
   decrypts and replays.
5. **Files (P1).** The user browses volume `data`, edits `config.yml` (≤ 1 MiB) with a conflict check, uploads a 2 GiB
   archive that resumes after the network drops, and downloads a folder as `.tar.zst`. *Test:* sandbox with a cut
   connection mid-upload; sha256 equal at both ends.
6. **Port forwarding (P1).** `ever-one forward db 5432` lets a local `psql` connect; `ever-one db shell db` starts the
   local `psql` with a one-hour read-only role. *Test:* sandbox PostgreSQL; the role expires.
7. **Production guard (P1).** A member opens a terminal on `production`: refused (403) without `console:exec` there; an
   admin must give a reason, the session is announced to admins (H17) and recorded when the workspace policy says so.
   *Test:* role matrix; audit and event asserted.
8. **Watch together (P2).** A second admin watches the session read-only and sees who is typing. *Test:* two browsers,
   presence frames.

## 3. Decisions

### 3.1 Sessions and the channel

1. **One channel for every interactive stream:** the existing console relay and WS `/rt/console/{id}` (constitution IV
   exception: ordered, lossless, bounded, never persisted in Postgres, the outbox or a repository; R60 frames; 64 KiB
   scrollback; 1 MiB frames; a slow client is dropped and re-syncs). The relay code is reused; sessions gain kinds.
2. **`p_console.sessions` gains** `kind` (`program` = the existing `0` console, the default for existing rows | `exec` |
   `attach` | `debug` | `pod` | `host` | `forward` | `run` | registered kinds), `resource_id`, `environment_id`,
   `target_id`, `server_id`, `process_key`, `command` (argv ≤ 1 KiB, never environment values), `tty`, `reason`,
   `recording` (`off|output|output+input`), `bytes_in`, `bytes_out`, `exit_code`.
3. **The seam:** new contract `crates/contracts/terminal` (T1): `SessionBackend { kind(), single_writer(), open(&Open)
   -> Result<Rendezvous, TerminalError> }` and the `TerminalSessions` registry. `console` registers `exec`, `attach`,
   `debug`, `pod` and `forward` by calling H03's `WorkloadTarget::exec` through the `WorkloadTargets` slot, and `run`
   (H19's interactive one-off runs, through `WorkloadTarget::run_attach`; recorded when the environment's policy says
   so, decision 16); `compute` registers `host`; `vms` registers `vm-serial` (H31, `single_writer = true`). `console`
   depends on no other plugin.
4. **Rendezvous, not proxying:** opening a session mints a session-scoped token (only its hash stored, the runner
   agent's mechanism) and sends `exec.open { session, token, mode, process_key, command, tty, size }` over the H04
   link; the **agent dials `/rt/console/{id}`** with that token, so browser and agent meet on the replica that the
   path hash picks, exactly as runners do. H07's in-cluster agent does the same for pods; a cluster reached in
   apply mode without that agent is served by the session's own replica opening the API server's exec stream
   (`v5.channel.k8s.io`) with One's credential. The link's `pty` frame type (H04 decision 9) is not used for terminals.
5. **Shells:** `exec` runs `/bin/sh -c 'command -v bash >/dev/null && exec bash -l || exec sh -l'` with
   `TERM=xterm-256color` as the container's configured user; "no such file" → the console offers `debug`. A user
   override (e.g. `root`) is allowed only on BYO targets by holders of `console:host`.
6. **`attach`** connects to the main process's stdio (engine attach API; on close it detaches, never stops the
   process), shows the last 200 log lines first (H16 source read) and offers a line-input box (game servers, REPLs,
   phones).
7. **`debug`** starts an ephemeral container from the signed `ghcr.io/ever-co/ever-debug` image (spec 020 pipeline;
   contents MIT/Apache-2.0/BSD only: uutils coreutils, a permissively licensed shell, `ever-fs`, curl, jq) joined to the
   target's PID and network namespaces, read-only root, removed at session end; the target's files are at
   `/proc/1/root`. Kubernetes uses an ephemeral container with `targetContainerName`. On platform targets it runs under
   the target's sandbox runtime (H30).
8. **`host`** is off per server (`p_compute.servers.host_shell_enabled`), enabled by an owner/admin holding
   `console:host`, and exists only on BYO servers. On a container-packaged agent it starts a privileged `ever-debug`
   helper with `--pid=host` that enters the host namespaces with the agent's own `nsenter` subcommand (no util-linux);
   on a binary-packaged agent (H04 Q-H04-1) the agent spawns the login shell itself. Staff on Ever-managed nodes use
   the same path with `admin:staff` and a recorded reason.
9. **Agent checks:** the agent runs `exec.open` and `files.*` only for containers labelled `ever.managed=true` of the
   session's workspace (H05 decision 4), refuses others, and writes the echoed principal and session id to its local
   audit log (`/var/lib/ever-one/audit.log`, 10 MiB × 5).

### 3.2 Access

10. **Permissions** (`console` plugin): `console:read` (watch), `console:write` (type into `program` sessions),
    `console:create`, `console:exec` (open and type into `exec|attach|debug|pod`), `console:host`, `console:files-read`,
    `console:files-write`, `console:forward`, `console:recordings` (play and delete recordings). Defaults: owners and
    admins hold all; members hold `console:exec`, `console:files-read`, `console:forward` on non-protected environments;
    viewers hold none of the new tokens. H23 adds per-environment bindings; without them, protected environments
    (`production` by default, H01 decision 4) need an admin.
11. **Protected environments:** a session or a file write needs a `reason` (≥ 10 characters, in the audit), emits
    `terminal.session_opened` (H17 `security`, notifies admins by default) and follows H23's approval rule when one is
    set (default none).
12. **Secrets:** R80/R81 ("production values never reach a console") govern the hosted `0` console and stay as they
    are. An exec session can read its container's environment; that is why the token is admin-only on protected
    environments and every session is audited (Q-H18-1).
13. **Lifetimes:** idle 15 min (no input, no output) → closed; maximum 8 h (policy 1–24 h); 5 concurrent sessions per
    person; per workspace a plan quota `console.terminals` (Hobby 2, Pro 20, Enterprise 100, H24). Access is re-checked
    every 60 s: losing the permission, the membership or the resource ends the session within 60 s.
14. **Watching:** holders of `console:exec` on the environment may watch a live session read-only (presence shows who);
    only the opener types unless the opener grants write to a named watcher (`single_writer` kinds refuse).

### 3.3 Audit and recording

15. **Audit (always):** `console.session_opened|closed` rows (who, kind, resource, environment, process, command,
    reason, duration, bytes, exit code, recording id); file writes, uploads, deletes and mode changes record the path,
    size and sha256; reads and downloads record the path and size, never content.
16. **Recording policy** (`p_console.policies`, per workspace and environment kind or id: `recording`, `require_reason`,
    `max_hours`): default `off` everywhere (Q-H18-2); `output+input` must be chosen explicitly (it captures typed
    passwords). The relay writes asciicast v2 lines (`[t, "o"|"i", data]`), zstd-compressed, encrypted with age to the
    workspace's recording recipient (an X25519 key pair; private key sealed in `secrets-ever`), uploaded in 5 MiB parts
    through the `storage` contract under `console-recordings/<workspace>/<session>.cast.zst.age`. Recording in the relay
    means a node cannot skip it; a crash keeps every uploaded part.
17. **Playback** streams the decrypted cast to holders of `console:recordings` into the asciinema player (Apache-2.0)
    in the console; retention 30 days (1–365), deleted by schedule; deletion is audited.

### 3.4 Files

18. **Scope:** volumes attached to the resource (H13), unattached volumes of the environment, declared container paths
    (`files.paths` per process, default none) and, for admins, the container's root filesystem read-only via `debug`.
    The console asks H13's `VolumeTarget::locate` where a volume lives (target, node, engine name or PVC, consumer
    mounts, owner uid, state) and refuses a `locked`, `moving`, `restoring` or `deleting` volume with that reason; an
    unattached encrypted volume is opened (and unlocked) by H13 for the session's length only.
19. **Mechanism on nodes:** `files.*` commands run the `ever-fs` helper (a Rust binary in the `ever-debug` image) in a
    short-lived container with `--network none`, a read-only root and the volume mounted at `/v` (read-write only for
    write operations), as the volume's owner uid when known; the helper is reused for 60 s across consecutive
    operations. Kubernetes: a helper pod mounting the PVC on its node, or, for a ReadWriteOnce PVC in use, an ephemeral
    container in the using pod reading `/proc/1/root/<mountPath>`.
20. **Operations and limits:** list (≤ 5,000 entries a page), stat, read (editor ≤ 1 MiB, text detection; larger or
    binary files download), write (temp file + rename; `If-Match` on mtime + size + sha256 against lost updates),
    mkdir, rename/move within one volume, chmod/chown (BYO only), delete (recursive needs the entry count confirmed),
    upload (8 MiB chunks, resumable by upload id and offset, ≤ 10 GiB a file, sha256 verified), download (streamed;
    folders as `.tar.zst`; ≤ 50 GiB), name search (≤ 10,000 entries scanned).
21. **Path safety:** `ever-fs` resolves every path inside the root with `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_SYMLINKS
    | RESOLVE_NO_MAGICLINKS)` (kernel ≥ 5.6; H04 requires 5.10), refuses `..`, device files, FIFOs and sockets, and
    never follows a symlink out of the root.
22. **Transfer traffic** through One counts as egress at cost (H24 `EgressBytes`, detail `files`).

### 3.5 Port forwarding and the CLI

23. **Forward:** `ever-one forward <resource>[/<process>] [<local>:]<port>` → action `console.forwards.open`
    (`console:forward`) → session `kind=forward`; the CLI dials `/rt/console/{id}` and multiplexes up to 64 local
    connections as binary `data` frames with stream ids; the agent's `tcp.open { container, port }` (new `node-proto`
    command) connects to the container's address on the environment network (no published port needed); Kubernetes
    uses `pods/portforward`. Idle 30 min, maximum 12 h, 8 forwards per person; bytes count as egress (`detail
    forward`). Browser-based forwarding is not built.
24. **`ever-one db shell <database> [--client psql] [--write]`:** a forward to the database port plus the local client,
    with credentials from H14's ephemeral-credential operation (a role valid 1 h, read-only unless `--write`, which
    needs `databases:write` on that environment) passed through the client's environment (`PGPASSWORD`,
    `MYSQL_PWD`, `REDISCLI_AUTH`), never argv. Allowed clients: `psql`, `pg_dump`, `pg_restore`, `mysql`, `mariadb`,
    `mysqldump`, `valkey-cli`, `redis-cli`, `mongosh`, `clickhouse-client`.
25. **CLI commands:** `ever-one shell <resource> [--process web] [--replica 2] [--debug]`, `ever-one exec <resource>
    -- <cmd…>` (no TTY; stdout, stderr and the exit code; for scripts), `ever-one attach <resource>`, `ever-one ssh
    <server>` (host shell), `ever-one cp <src> <dst>` (local ↔ `<resource>:<volume>/<path>`, resumable). They use the
    API key or the device login (exists: the `cli` plugin) and the same actions as the console.
26. **MCP and the assistant:** PTY sessions are not MCP tools; `console.exec` (non-interactive, ≤ 60 s, output ≤ 64 KiB)
    and `console.files.list|read|write` are, marked `destructive` where they change state; on protected environments
    the assistant must show the command and the reason and get the person's confirmation first.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/terminal` | T1 | new: `SessionBackend`, `TerminalSessions`, `Open`, `Rendezvous`, `TerminalError` |
| `crates/contracts/deploy` (`workload_target`) | T1 | `ExecRequest.mode` (`exec|attach|debug|forward`), `ExecRequest.rendezvous` (H03, additive) |
| `crates/contracts/node-proto` | T1 | `exec.open` with rendezvous and `scope: container|host`, `tcp.open`, `files.*` (stat, write chunk, rename, chmod, delete, search) |
| `crates/plugins/console` | T4 | session kinds, backends, access rules, files and forward APIs, policies, recordings, actions |
| `crates/plugins/compute` | T4 | `host` backend; `host_shell_enabled` per server |
| `crates/plugins/target-node`, H07's adapter | T4 | `exec` with rendezvous for every mode |
| `crates/runner-agent` (agent) | — | session dial-in, engine exec/attach, debug container, `nsenter`, `tcp.open`, `ever-fs` helper launcher, local audit log |
| `deploy/docker/ever-debug` | — | the signed debug/helper image with `ever-fs` |
| `crates/server` | T5 | CLI `shell|exec|attach|ssh|cp|forward|db shell` |
| `packages/plugins/console` | — | Terminal and Files tabs (H25 `resourceTabs`), host shell on the server page, recordings page, policies |

## 5. Acceptance criteria

- **A-H18-1** Every existing console test passes; existing sessions read as `kind = program`.
- **A-H18-2** `exec` opens in ≤ 2 s on `node-sandbox` (Docker and Podman) and on `kube-sandbox`; resize, colours and
  re-attach with scrollback work; bash/sh fallback and the `debug` offer on a distroless fixture.
- **A-H18-3** With three `serve` replicas, every session's browser and agent meet on one replica (path hash), and no
  terminal byte is written to Postgres or the outbox (statement counters during a session; control: a `program`
  session's bookkeeping rows exist).
- **A-H18-4** The agent refuses `exec.open`/`files.*` for unlabelled or other-workspace containers (control: a labelled
  container of the session's workspace succeeds).
- **A-H18-5** The permission matrix (role × environment × kind) holds; protected environments require a reason and emit
  `terminal.session_opened`; losing access ends a live session within 60 s.
- **A-H18-6** Idle and maximum lifetimes and the per-person and per-workspace limits are enforced (fake clock).
- **A-H18-7** Recording off writes nothing to storage; `output` records only output; the recording decrypts with the
  workspace key and replays byte-exact; a killed relay keeps uploaded parts.
- **A-H18-8** Host shell is impossible on platform targets and on servers with it disabled; on an enabled BYO server it
  runs in the host's namespaces (hostname and PID 1 checks).
- **A-H18-9** `ever-fs` refuses every escape fixture (symlink, `..`, hardlink to `/etc`, magic link, device file); a
  plain file inside the root is a known-good control.
- **A-H18-10** A 2 GiB upload survives a connection cut and resumes; sha256 matches; a stale `If-Match` write is refused.
- **A-H18-11** `ever-one forward` carries 64 parallel connections; `db shell` connects with a role that stops working
  after 1 h (fake clock in H14's fake engine) and never appears in argv (process list check).
- **A-H18-12** `ever-one exec` returns the remote exit code and separate stdout/stderr.
- **A-H18-13** H31's `vm-serial` kind (or a test backend registered the same way) opens through the seam with one writer.
- **A-H18-14** Every action is reachable from REST, CLI and MCP (surface parity; PTY kinds listed as REST/CLI/console).

## 6. Not in this spec

The `0` hosted console; restart, stop and inspect of processes (H05, H10); volume lifecycle (H13); one-off jobs in a
resource's image (H19); database roles and credentials (H14); approval rules (H23); sandboxing of debug containers
(H30); the VM serial backend (H31); browser-based port forwarding and SFTP/SCP endpoints (later; `ever-one cp` covers
copying); debugging CI runner jobs over SSH (H33); sharing sessions outside the workspace (never). A command line in the
browser needs nothing more: the Terminal tab and the existing `0` console cover it.

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H18-1 | Production secrets in an exec session (R81 covers only the `0` console) | Allowed for admins with a reason, audited and announced; members need an explicit H23 binding. |
| Q-H18-2 | Recordings, which store terminal output (content) in object storage (constitution III) | Off by default; a workspace admin enables it per environment; input recording only when chosen explicitly. |
| Q-H18-3 | Host shells | BYO servers only, off per server until an owner/admin enables it. |
| Q-H18-4 | Who may watch a live session | Holders of `console:exec` on that environment, read-only. |
| Q-H18-5 | Debug image contents | Permissive-only tools (uutils, a permissive shell, curl, jq, `ever-fs`); no GPL binaries in the published images. |
| Q-H18-6 | Limits | Editor 1 MiB, upload 10 GiB, download 50 GiB, idle 15 min, maximum 8 h, forwards 12 h. |
| Q-H18-7 | Two-person approval for production terminals | Not by default; H23 rules can require it. |

## 8. Constitution check

I (the console plugin extended; other session kinds through a contract slot; no sibling edges) ✓ · II (xterm.js MIT,
asciinema player Apache-2.0, debug image permissive only) ✓ · III (no terminal byte in Postgres; recordings only when the
workspace opts in, encrypted; file content never in audit) ✓ · IV (the console exception, unchanged rules) ✓ · V (A-H18-2
open latency) ✓ · VI ✓ · VII (controls on every refusal) ✓ · VIII (nothing new required; recordings need object storage
only when enabled) ✓ · IX (A-H18-14; PTY is not an MCP shape, `console.exec` is) ✓ · XI ✓ · XII ✓ · XIII (D-H0; the `0`
console and R80/R81 unchanged) ✓.
