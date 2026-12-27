# Plan H05: the node runtime

Spec: [spec.md](spec.md).

## 1. Agent modules (`crates/runner-agent`, behind feature `node`)

| Module | Responsibility |
|---|---|
| `engine` | trait `Engine { info, pull, create, start, stop, remove, inspect, list(labels), logs, exec, stats, networks, volumes, events }`; `docker` (bollard over the unix socket), `podman` (bollard over Podman's API socket + quirks), `fake` (tests) |
| `desired` | the node desired state (from `apply`), persisted without secret values; generation guard; Compose export (spec 7a) through `crates/formats` writers |
| `reconcile` | diff desired vs engine (by labels) → actions; runs on `apply`, on engine events, every 30 s, and offline |
| `supervisor` | probes per process (run from the node into the container's network namespace), restart back-off, crash-loop detection, OOM detection from engine events |
| `status` | state-change events + 5-minute snapshot with hash (spec 12a); typed "cannot start" errors (spec 16a) |
| `rollout` | executes H10's strategy object per process: rolling/recreate; edge upstream calls (H06 `edge.apply` locally); drain by the edge's in-flight count |
| `pull` | digest pulls with just-in-time credentials; pre-pull |
| `logs` | engine log follow → batches (bounded) → link |
| `stats` | engine stats + cgroup files → metric batches (H16 defines the series) |
| `prune` | disk-pressure and weekly image pruning against `keep_images[]` |
| `inventory` | managed and unmanaged containers, images, volumes, networks, disk per mount; `adopt.stop|restore` checked against the signed plan id (spec 4) |

## 2. Control side (`crates/plugins/target-node`)

- `compile(workload, placement) → NodeDesired` (merging every resource placed on the node; the node's full
  desired state is assembled from `p_resources` rows whose placement points at the node target).
- `plan`: send `apply --plan` with the would-be state; map the agent's per-process actions to H03 `Plan`.
- `apply`: send `apply` with the idempotency key; await `result` or poll `observe`.
- `observe`, `logs`, `exec`, `metrics`, `destroy` (apply without the resource's processes), `export` (labels →
  Compose file + volume archive requests to H13).

## 3. Compose mapping

The typed Compose Specification reader is `crates/formats::compose`, H37's T2 crate (H22's `catalog convert` reads
through it too). This spec owns the mapping from the reader's typed document to a v2 manifest `stack` plus the import
report (spec decision 17). YAML parsing with a maintained fork of the archived `serde_yaml` that keeps its MIT OR
Apache-2.0 licence (`serde_norway`).

## 4. Tests

- Agent unit tests with the `fake` engine (all supervision and rollout logic, fake clock).
- `node-sandbox` CI: Debian + Docker, Fedora + Podman (rootful), Ubuntu + Podman rootless (BYO only).
- Load test for rollouts: a tiny Rust HTTP server image with a `/healthz` toggle and a request counter; `oha`
  (MIT) as the load generator.

## 5. Phases

1. Engine trait + Docker provider + desired/reconcile + `target-node` create/observe/destroy; network isolation
   (A-H05-1 partial, 6, 7, 12).
2. Supervisor (probes, restarts, crash loop, OOM, limits), runtime options, GPU flag, status push (A-H05-4, 5, 11, 13,
   14).
3. Rollouts with H06's edge; fail-fast causes; drain by in-flight count (A-H05-2, 3, 16) — needs H06 phase 1.
4. Podman provider; conformance on both (A-H05-1).
5. Pulls with credentials, pre-pull, keep-set prune (A-H05-9, 10); Compose import through `crates/formats` (A-H05-8).
6. Inventory, adoption guard, Compose export (A-H05-15, 17); console process list and server Containers tab; docs
   `docs/platform/deployments.md` (servers section).
