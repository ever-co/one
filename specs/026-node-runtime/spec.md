# Spec H05: The node runtime — running workloads on a server

**Parents:** [H03](../024-compute-targets/spec.md) (the `WorkloadTarget` trait and conformance suite),
[H04](../025-node-agent/spec.md) (the agent, `node-proto` `apply`/`observe`/`logs`/`exec`),
[H01](../022-resource-model/spec.md) (workloads, releases).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The node adapter**: `WorkloadTarget` for `node` targets — plan, apply, observe, logs, exec, metrics, destroy, export | new plugin `target-node` (`crates/plugins/target-node`) |
| **The `container-engine` contract** inside the agent, with providers **Docker Engine** (default) and **Podman** | `crates/contracts/node-proto` (engine-neutral commands) + agent modules `engine::docker` (`bollard`, Apache-2.0), `engine::podman` (its Docker-compatible API socket) |
| **The node desired state**: what the agent must run for every process placed on it | `node-proto` `apply` payload |
| **Process supervision on the node**: health checks, restart policies, resource limits, logs capture | agent `supervisor` module |
| **Zero-downtime rollouts on one node** with the edge (H06): start new → healthy → switch → drain → stop old | agent + `target-node` |
| **Stacks**: several processes deployed together with internal networking; Compose files imported to stacks | `target-node` + `resources` import (H01); the Compose reader is H37's T2 crate `crates/formats` (`formats::compose`), this spec owns the Compose → stack mapping |
| **Private registry pulls** with credentials (H11 owns registries; this spec uses them) | agent `engine::pull` |

## 2. User scenarios

1. **Deploy an image to a node (P1).** Resource `web` (image `ghcr.io/acme/web@sha256:…`, port `http` 8080, 2
   replicas, 512 MiB, readiness `GET /healthz`) is placed on node `fra-1`. One plans "create 2 containers", the agent
   pulls, creates network `ever-<project>-<env>`, starts two containers with limits and labels, waits for readiness,
   reports `running`. *Test:* conformance suite on `node-sandbox` with Docker; then with Podman.
2. **A new release with zero downtime (P1).** Release 2 changes the image. With 200 requests/s through the edge,
   the rollout starts new containers, waits until ready, switches the edge upstreams (H06), drains the old ones for
   the grace period, stops them. *Test:* load generator records zero 5xx and zero connection resets.
3. **A failing release does not take the app down (P1).** Release 3's containers never become ready; after the
   rollout timeout the old containers keep serving, the deployment fails with the probe output, and H10's rollback
   policy applies. *Test:* broken image fixture; traffic unaffected.
4. **A crash loop is visible (P1).** A process exits with code 1 every 3 s; the agent restarts it with back-off, the
   resource turns `degraded` with "crash loop: exit 1, last 20 log lines", and the notification event fires (H17).
5. **A Compose stack (P2).** A user imports a `docker-compose.yml` (web + worker + Valkey); it becomes a `stack`
   resource with three processes on one network; `web` reaches `valkey:6379` by its name. *Test:* sample stacks.
6. **Resource limits hold (P2).** A process with 256 MiB that allocates 1 GiB is OOM-killed and reported as such.

## 3. Decisions

### 3.1 Engines

1. **Docker Engine is the default engine, Podman the second provider** (constitution I: two providers; the fake is
   the third, from H03). The agent speaks the Docker Engine API (Podman exposes the compatible API socket), so most
   code is shared; engine-specific differences (rootless Podman networking, cgroup delegation) are isolated in the
   provider module and covered by the conformance suite on both.
2. **No cluster mode of the engine is used.** Multi-node placement is One's own scheduler (H26); the engine runs
   single-node containers only.
3. **Supported engine versions:** Docker Engine current and previous major; Podman ≥ 4.9. Validation (H04) refuses
   older engines with an upgrade hint.

### 3.2 Naming and ownership on the host

4. **Everything One creates carries labels**: `ever.workspace`, `ever.project`, `ever.environment`,
   `ever.resource`, `ever.process`, `ever.release`, `ever.replica`, `ever.managed=true` (engine labels on nodes use
   the `ever.<key>` form; Kubernetes objects use `one.ever.co/<key>`, H07). The agent acts only on objects with
   `ever.managed=true`; it never touches the user's other containers, networks or volumes (an orphan scan reports,
   never deletes, unlabelled objects). The server's **inventory** (containers, images, volumes, networks, disk use per
   mount; managed and unmanaged) is reported for the server page. **The one exception** is H37's migration
   assistant: `adopt.stop|restore` acts on unlabelled containers, and only on those the person selected in an
   adoption plan whose id One signed into the session (H04 decision 14); the agent refuses every other object.
5. **Names:** container `ever-<resource-key>-<process>-<replica>-<definition>`: the resource key is the resource's id,
   with a ref instance's label after it; the definition is the first 12 of the template hash (H10), else of the
   release. A resource id belongs to one environment (spec 022: a resource is a row of one environment; a promotion
   goes to the same-named resource of the other environment, another id), so names never meet across environments,
   and a name is the replica's identity on its node (its plan, health and files). The agent refuses a node state,
   whole or scoped, in which two processes take one name, before it changes anything. Network
   `ever-<project-id>-<env-name>` (one bridge network per project-environment; processes of one environment reach each
   other by process name and by `<resource>.<env>.internal`, H26 adds cross-node DNS); volume
   `ever-<volume-id>` (H13). Networks are **isolated by default**: no traffic between two project-environment
   networks on one node, and none from workloads to the agent's or edge's admin endpoints; the edge reaches upstreams
   by joining each network it serves. Names are generated per replica, so a Compose `container_name` is ignored and
   reported (it would forbid replicas).
5a. **The host a resource's outputs name** (closes the gap on one node): a database's URL host and an app's
     `internal_host` are `<resource>.<env>.internal`. The process that answers there (the database's process with a
     port; the app's primary process, its first process with a port that is no helper only the app reaches, H68
     decision 12, the one `internal_url` and `port` point to with its first port) is reached by that host on
     its environment's network as well as by its process name. The workload says which host and which process
     (`internal_host`); the node target puts the host in that process's `aliases`, and the engine sets it as a network
     alias. An app with no such process answers on no internal host: its outputs `internal_host`, `internal_url` and
     `port` have no value, so a reference to them fails the release (H09 decision 9) rather than naming a host nothing
     answers on. A new replica gets it at create. A running replica that lacks it is not recreated and its template hash
     does not change: the next apply disconnects it from its environment's network and connects it again by its names
     at the address it had, with no restart (a short network blip, said on the plan line as "answers on `<host>`, no
     restart"). The agent does this under its apply's serialisation, and its runs take their addresses under the same
     lock, so no container it starts takes the address in between. Where the engine refuses the old address, the
     replica connects again without it, so it is never left off its network, and the node's plan reports its new
     address (`rejoined`). The pin is the IPv4 address: on an environment network with IPv6, the replica's IPv6
     address changes. On an engine that cannot pin (Docker before 25), the fallback is the normal path: the address
     changes once and the replica's open connections end. A database attached from outside or placed in a cluster
     namespace, and a ref's own instance of a resource, get no host. DNS across nodes stays H26.

### 3.3 The node desired state

6. **`apply` carries the full desired state for the node** (all processes of all resources placed on it), not a
   diff: `{ generation, networks[], processes[] { key, image digest, command, args, env (values and
   secret refs), ports, mounts, limits, probes, restart, user, labels, replicas, rollout }, routes[] (to H06) }`. The
   agent computes its own diff against the engine and returns a plan before acting when asked (`apply --plan`);
   One's `plan` (H03) uses this. Full-state apply makes retries idempotent and makes the agent's offline reconcile
   (H04 decision 12) trivial.
7. **Generations:** the agent rejects an `apply` whose generation is older than the last applied one (a stale
   command after a partition cannot roll a node back).
7a. **Effective state on the node:** the agent keeps the effective spec of every resource it runs (no secret
    values) and can write it out as a Compose file (the agent's `export` subcommand), so a node's workloads can be inspected
    and re-run with plain engine tools (constitution III; H37 uses the same writer).

### 3.4 Supervision

8. **Health checks** are run by the agent, not by the engine's built-in healthcheck (portable across engines and
   observable), from the node's side into the container's network namespace, so images need no `curl` or `wget`:
   HTTP (status 200–399 within timeout), TCP connect, or exec (exit 0), with `initial_delay`,
   `period`, `timeout`, `success_threshold`, `failure_threshold` (defaults 5 s, 10 s, 3 s, 1, 3). Startup probes gate
   liveness. Readiness gates edge traffic (H06).
9. **Restart policies:** `always` (default for long-running), `on-failure`, `never` (jobs). Back-off 1 s → 5 min,
   reset after 10 minutes healthy. **Crash loop** = 5 restarts in 10 minutes → condition `CrashLoop` on the resource.
   During a rollout a crash loop of the new replicas fails the rollout at once and H10's rollback policy applies;
   outside a rollout it raises the event and keeps backing off.
10. **Limits:** CPU (millicores → CFS quota), memory (hard limit; reservation = 50 % unless set), pids (default
    4096), ephemeral storage (best effort: writable layer size reported; enforced only with a supporting storage
    driver), `nofile`. OOM kills are reported with the process key.
10a. **GPU passthrough flag:** `resources.gpu: all | <count>` (H01 workload, additive) maps to the engine's device
     request for the node's GPUs; placement requires the `gpu` capability (from H04 facts). Sharing, partitioning and
     GPU metrics are a later spec.
11. **Security defaults** (mirroring the fleet pattern of spec 021 decision 12, adjustable per process only where
    the target allows): non-root user when the image declares one (warning when it runs as root), `no-new-privileges`,
    all capabilities dropped except the engine defaults the process requests explicitly, seccomp default profile,
    no privileged containers (`privileged_allowed` capability is false on platform targets; BYO nodes can allow it per
    resource with an audit row), no host network, no host PID, no Docker socket mounts on platform targets. H30 adds
    sandboxed runtimes.
11a. **Typed runtime options** (`Process.runtime`, H01 workload, additive): `cap_add[]` (from an allow-list),
     `sysctls` (namespaced keys only), `devices[]`, `shm_mib`, `tmpfs[] { path, size_mib }`, `init`, `stop_signal`,
     `hostname`, `extra_hosts[]`, `ulimits`, `read_only_root`. Platform targets refuse `devices[]`, capabilities
     outside the allow-list and host-namespace sysctls by policy at placement time (a typed problem, not a runtime
     failure); BYO nodes allow them with an audit row. There is no free-form engine-flag passthrough.
12. **Logs:** the agent reads container stdout/stderr through the engine's log stream (json-file or journald
    driver, rotation 10 MiB × 5 by default), tags each line with the process key and release, and ships batches
    over the link to the `logs` plugin under its residency rule (rule R79). Local tail works offline.
12a. **Status push:** the agent sends process state changes as events the moment they happen (started, ready, not
     ready, exited with code, OOM, restarting) plus a full observed snapshot with its hash every 5 minutes; One acts
     only when the hash changes. A resource's phase and conditions (H01 decision 10) are an aggregate of its
     processes' states and readiness (`running` when every process has its ready replicas, `degraded` when some do not
     or one crash-loops), computed by the same function for every target's `observe` (H03), and pushed live through
     the outbox.

### 3.5 Rollouts on a node

13. **Strategy `rolling` (default).** The rollout strategy object is H10's (`rollout { strategy, max_surge,
    max_unavailable, min_ready_seconds, timeout_seconds, … }`); this section is how a node executes it. For each
    replica: start the new container (on a fresh host port or socket), wait for readiness (and `min_ready_seconds`),
    add it to the edge upstreams, remove one old replica from the upstreams, wait until the edge reports no in-flight
    request to it or the drain period ends, whichever is first (`termination_grace_seconds`, default 30; the fleet's
    15 s pre-stop sleep is the default `pre_stop`, which may instead be an exec command), send SIGTERM (or the
    process's `stop_signal`), then SIGKILL after grace. `max_surge` 1, `max_unavailable` 0 by default.
14. **Strategy `recreate`:** stop all, start all (for processes that cannot run twice: singletons, some workers);
    chosen per process (`singleton: true` in the manifest forces it).
15. **Processes without routes** (workers) roll with the same order minus edge steps; they get SIGTERM and the grace
    period to finish work.
16. **The rollout timeout** (H03 decision 12, default 10 minutes) abandons the new replicas, keeps the old ones, and
    reports the failure with the last probe results and logs.
16a. **"Cannot start" fails fast:** causes the agent can see before any probe (image pull refused or missing, port
     taken, not enough memory or disk, invalid mount, refused runtime option) are reported within seconds as typed
     errors on the deployment (`ImagePull`, `PortInUse`, `Insufficient { resource }`, `Mount`, `Policy`), instead of
     waiting for the rollout timeout; the old replicas keep serving. When a fixed host port or a singleton forces
     stop-first, the plan says so before the deploy (H03 decision 2).

### 3.6 Stacks and Compose

17. **A stack is a resource with several processes**; processes share the environment network and start in
    dependency order (`depends_on` with condition `started` or `healthy`). Compose files are read by
    `crates/formats::compose` (H37's T2 crate; H22's conversion tooling reads through it too); this spec owns the
    mapping to a stack. Imported stacks get replicas, rolling updates and health gates like any resource. Compose
    import maps: `services` →
    processes, `image`/`build` → image role (H11 builds), `ports` → ports with exposure (public only when a route or a
    TCP exposure is declared, H06), `environment`/`env_file` → H09 variables, `volumes` → H13 volumes or bind mounts
    (bind mounts only on BYO nodes), `healthcheck` → probes, `deploy.resources` → limits, `deploy.replicas` →
    replicas, `restart` → restart policy, `command`/`entrypoint`, `user`, `labels`, `cap_add`/`sysctls`/`devices`/
    `shm_size`/`tmpfs`/`init`/`stop_signal`/`ulimits` → decision 11a's options. `container_name` is ignored (decision
    5). Unsupported keys are listed in the import report, never silently dropped.
18. **Compose is an import format, not a runtime**: what runs is always the workload spec, so the same stack can
    move to Kubernetes (H07).

### 3.7 Images

19. **Pull by digest only** (releases pin digests, H01). Registry credentials come from H11's `image-registry` contract,
    delivered just in time; the agent logs in for the pull and forgets. Platform targets pre-pull the next release's
    images before the rollout starts (shorter rollouts).
20. **Disk hygiene:** the agent prunes images not in the node's keep set when the engine's disk is above 80 % (and
    weekly), oldest first, and reports disk pressure as a node event above 90 %. The keep set is exact, not a
    heuristic: `apply` carries `keep_images[]`, the node's share of H01's `Releases::keep_set` (the current release
    and the rollback set, by default the previous two releases of each resource placed there), so a rollback never
    needs a pull of an image the agent deleted.

## 4. Plugin and crate surface

| Crate | Tier | Change |
|---|---|---|
| `crates/plugins/target-node` | T4 | new: `WorkloadTarget` for `node`; workload → node desired state; plan from the agent's plan; logs/exec/metrics through H04's command channel |
| `crates/contracts/node-proto` | T1 | `apply` payload, plan result, observed state, process events |
| `crates/runner-agent` (agent) | — | `engine::{docker,podman}`, `supervisor`, `rollout`, `pull`, `logs`, `prune` |
| `crates/plugins/resources` + `apps` | T4 | `stack` kind registration; Compose → stack mapping (reading through H37's `crates/formats`) used by `resources import` |
| `crates/compute-conformance` | T6 | node adapter wired against `node-sandbox` (Docker and Podman) |

## 5. Surfaces

No new top-level surfaces: resources deploy through H03/H10 actions. New: `ever-one resources import
docker-compose.yml --project p --env e`; the resource page's process list (replicas, restarts, last exit, limits,
health) and a "Containers" tab on the server page (labelled objects, orphans report).

## 6. Acceptance criteria

- **A-H05-1** `compute-conformance` passes for `target-node` on Docker and on Podman (`node-sandbox`).
- **A-H05-2** Zero 5xx/resets during a rolling release under load (scenario 2), with a known-good control that uses
  `recreate` and observes errors.
- **A-H05-3** A never-ready release leaves the old replicas serving and fails with probe evidence (scenario 3).
- **A-H05-4** Crash loop detection and back-off timings (fake clock in agent tests).
- **A-H05-5** Limits enforced: OOM kill reported; CPU quota measured within 10 %.
- **A-H05-6** The agent never touches unlabelled objects (a user container survives every apply/destroy; orphan
  report lists unlabelled `ever-*` names without acting).
- **A-H05-7** Stale-generation `apply` refused.
- **A-H05-8** Compose import maps every key of decision 17; unsupported keys appear in the report (fixture set of
  30 real-world Compose files).
- **A-H05-9** Pull by digest with private-registry credentials; credentials not left in the engine's config files.
- **A-H05-10** Disk pressure prune keeps current and previous-two release images.
- **A-H05-11** Security defaults applied (inspect: no-new-privileges, capabilities, seccomp); privileged refused on
  platform targets and audited when allowed on BYO.
- **A-H05-12** Two project-environments on one node cannot reach each other (connection attempts fail both ways); a
  control pair in one environment can.
- **A-H05-13** Process state changes reach the resource status within 2 s of the engine event; a snapshot with an
  unchanged hash causes no write; the same aggregate function gives the same phase for the fake target and the node.
- **A-H05-14** Each typed runtime option of decision 11a appears in the container (inspect); `devices[]` and
  non-allow-listed capabilities are refused at placement on platform targets and audited on BYO.
- **A-H05-15** `adopt.stop` acts only on containers listed in a signed adoption plan; any other id, or an unsigned
  plan, is refused and every user container survives (inventory diff).
- **A-H05-16** Each "cannot start" cause of decision 16a is reported as its typed error within 10 s, with the old
  replicas still serving; drain ends as soon as in-flight requests reach zero (counter test with a slow request).
- **A-H05-17** The node inventory lists managed and unmanaged containers, images, volumes and disk use per mount; the
  agent's Compose export of a running stack re-runs with plain engine tools (sandbox).
- **A-H05-18** On one node, another resource's container in the environment resolves a database's URL host and an
  app's `internal_host` (sandbox). A replica made before its host keeps its container, its start, its address and
  an open connection while it moves onto the host; the plan line says "answers on `<host>`, no restart" and the
  next plan changes nothing. With an engine that refuses the old address (fake engine), the replica is back on its
  network and the plan reports its new address.
- **A-H05-19** A node state in which two processes take one container name (one resource id in two environments with
  one definition), whole or scoped against another scope's processes, is refused naming the container and both
  processes, and nothing on the node changes; two environments' processes of one workload, as One compiles them, take
  distinct names.

## 7. Not in this spec

Edge, domains, certificates (H06); volumes beyond bind/named mount plumbing (H13); multi-node scheduling, replicas
across nodes and the mesh (H26); builds (H11); jobs (H19); sandboxed runtimes (H30); the rollout strategy object and
rollback policy (H10); the Compose reader itself (H37 `crates/formats`); adopting hand-run containers (H37); GPUs
beyond the passthrough flag of decision 10a (a later spec).

## 8. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H05-1 | Agent-run health checks or the engine's healthcheck | Agent-run (decision 8). |
| Q-H05-2 | Default drain and grace | 30 s termination grace with a 15 s pre-stop sleep for routed processes. |
| Q-H05-3 | Bind mounts on platform targets | Refused for customer workloads; BYO only. Exception: platform-internal service nodes that the installation's operator runs (H34 storage nodes) may declare host paths in their own manifests. |
| Q-H05-4 | Rootless Podman as a provider mode | Supported for BYO nodes; platform targets use rootful engines with H30 isolation. |
| Q-H05-5 | Full status snapshot interval | 5 minutes (events in between). |
| Q-H05-6 | Image keep set on a node | Current release + the previous two per resource (H01 retention decides which releases exist). |

## 9. Constitution check

I (an adapter plugin; engine providers ×2 + fake) ✓ · II (`bollard` Apache-2.0) ✓ · III (labels make every object
exportable; uninstall keeps workloads, H04) ✓ · IV (process status and restarts live) ✓ · V (rollout latency
budgets in the conformance report) ✓ · VII ✓ · VIII ✓ · IX ✓ · XII ✓ · XIII (D-H0) ✓.
