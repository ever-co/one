# Spec H37: Import and export — bring any app in, take everything out, move between installations

**Parents:** [H01](../022-resource-model/spec.md) (manifest v2, `resources import|export`, idempotent by name; decision 11
export before destroy), [H03](../024-compute-targets/spec.md) (decision 14: "export produces artefacts that re-import
(H37)"), [H05](../026-node-runtime/spec.md) (decision 17: the Compose → stack mapping; its plan names H37 as the owner of
the general import), [H07](../028-kubernetes-targets/spec.md) (decisions 26, 31–33: export layout, Helm stack sources,
secret placeholders), [H09](../030-config-secrets/spec.md) (decisions 24–25: `.env` import/export),
[H13](../034-volumes-storage/spec.md) (decision 34: `volumes.adopt`), [H15](../036-backups-restore/spec.md) (decision 28:
`external` restore = dump import), [H22](../043-service-catalog/spec.md) (decision 23: `catalog.convert`),
[H04](../025-node-agent/spec.md) (SSH, `node-proto`).
Constitution III ("No lock-in on any lapse path"): Ever sells the hosting, never the lock-in. App packaging formats follow
one rule, which this spec applies: one canonical manifest plus readers for the others.

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The import pipeline**: source → detect → parse → map → plan → apply, with a first-class **import report** | new plugin `imports` (schema `p_imports`, routes `/v1/imports`, `/v1/imports/exports`) |
| **Format readers and writers** shared by every plugin that needs them: Compose (full specification), Procfile, app descriptor JSON, YAML blueprints, Kubernetes manifests, Helm release records, proxy routing labels, host inventories, mapping profiles (`.env` stays H09's, templated Compose H22's) | new T2 library `crates/formats` (H05's Compose reader moves here from `apps`) |
| **Helm release adoption** from an attached cluster, gated on unchanged pod templates | `imports` + H07's renderer through actions |
| **Exports**: plain artefacts (manifest, Compose, Kubernetes, `.env`, README) and the encrypted **bundle** (config + data + secrets + optional images) for a project or a whole workspace | `imports` (program `exports.build`), `crates/formats` writers, spec 019 `pack` |
| **Bundle import into another installation** (hosted ↔ self-hosted, self-hosted ↔ self-hosted) with placement mapping and data restore | `imports` (source kind `bundle`) |
| **Server transfer between installations** with workloads kept running | action `compute.transfer_server`; `node-proto` `agent.reenroll` |
| **The migration assistant**: a read-only scan of a host or of another platform's exported configuration, a plan, data copy, adopt-in-place, cut-over checklist | `imports` (source kinds `host`, `tree`; uploads read through mapping profiles); `node-proto` `adopt.*` |

## 2. User scenarios

1. **A Compose project imports and deploys unchanged (P1).** A user drops `compose.yaml` + `compose.prod.yaml` + `.env`
   (web, worker, PostgreSQL, Valkey). The report maps every key, moves `POSTGRES_PASSWORD` into secrets, flags one
   `cap_add` as refused on the platform target, and offers PostgreSQL as a managed database or as a stack process. The
   user applies; the stack deploys. *Test:* an end-to-end run on `node-sandbox`.
2. **Nothing is lost silently (P1).** For a 100-file Compose corpus, every key of every file is either mapped or listed in
   the report. *Test:* key-path accounting (decision 6).
3. **Kubernetes manifests onto a VPS (P1).** A directory of Deployments, Services, an Ingress, a PVC and a CronJob imports
   into an `app` with a route, a volume and a job, placed on a node target. *Test:* sample set deploys and answers.
4. **Adopt a Helm release without a restart (P2).** On an attached cluster, release `shop` (revision 7) is imported in
   adopt mode: One renders the same chart with the same values, the dry-run diff shows no pod-template change, One takes
   field ownership, no pod restarts. *Test:* `kube-sandbox`; pod UIDs and `pod-template-hash` unchanged.
5. **Leave with everything (P1).** An owner exports project `shop` as a bundle encrypted to their age key: manifests,
   Compose and Kubernetes files, `.env` with values, database dumps and volume archives. On a laptop, `docker compose up`
   from the bundle's files serves the app without Ever One. *Test:* A-H37-10.
6. **Move from hosted to self-hosted (P1).** The bundle from scenario 5 imports into a self-hosted installation; resources
   map to its targets, data restores, the app deploys. *Test:* two e2e installations.
7. **Move a server without downtime (P2).** A server running 12 workloads moves from one installation to another; traffic
   never fails. *Test:* load during transfer, zero failed requests.
8. **Migrate from another self-hosted platform (P2).** The assistant scans `root@old-host` read-only, finds 4 Compose
   projects, a reverse proxy with routing labels and 6 named volumes, proposes 4 projects with routes and volumes, copies
   the data, adopts the stacks in place with < 60 s downtime each, and lists the DNS changes. *Test:* a sandbox host
   seeded with Compose stacks behind a label-routed proxy.

## 3. Decisions

### 3.1 The pipeline

1. **An import is a row and a program.** `p_imports.imports (id imp_…)` holds the source, detected formats, file digests,
   report, editable mapping overrides, plan and result. Program `imports.apply` (H02, exclusivity group
   `import:<project>`, `Queue`) applies it. Until `apply`, nothing outside `p_imports` changes (dry run by default).
2. **Sources:** `upload` (multipart ≤ 10 MiB, ≤ 200 files; archives unpacked with path-traversal and symlink checks),
   `paste` (one document), `git` (repository + ref + path through H08), `cluster` (an H07 target + namespace, objects or a
   Helm release), `host` (SSH read-only scan, decision 23), `tree` (a directory tree from an archive or a host path),
   `bundle` (decisions 18 and 21). Uploaded files are sealed with `Sealer` (AAD `imports:<id>`) in `storage` under
   `imports/<id>/`, and deleted on apply, discard or after 7 days (constitution III: the platform keeps addresses, not
   content).
3. **Detection order** (first match per file, overridable with `--format`): `ever-app.json` (H01) → Compose
   (`compose*.y*ml`, `docker-compose*.y*ml`, or a `services:` map) → Helm chart (`Chart.yaml`) → Kubernetes manifests
   (`apiVersion` + `kind`) → `Procfile` → app descriptor (`app.json` with `env`/`formation`/`addons`) → YAML blueprint
   (`services:` list with `type`) → `.env` → bundle (`bundle.json`) → a lone `Dockerfile` (H11 single app) → language
   detection (H11). Ambiguity becomes a finding asking the user, never a guess.
4. **Mapping targets manifest v2** (H01): readers produce a v2 document plus findings; `apply` invokes, **as the
   requesting person**, the owning actions through the `ActionRegistry`: `resources.import` (H01), H09's variable and
   secret import, H13 volumes, H14 databases, H19 jobs, H06 domain bindings. Each sub-action checks its own permission,
   so an import can never exceed the person's rights.
5. **The report** is a list of findings `{ severity: info | warning | blocker, code, file, path (line or JSON Pointer),
   message, suggestion }` with stable codes (`unsupported_key`, `mapped_with_change`, `secret_moved`, `refused_on_target`,
   `name_conflict`, `build_needs_source`, `unknown_kind`, `interpolation_unset`, `generator_mapped`, `domain_unverified`,
   `external_volume`, `profile_skipped`, `hook_mapped`, …). Blockers stop `apply`; the user resolves them by editing the
   mapping (`imports.update_mapping`) or the source. Findings never quote a secret-looking value (spec 021's rule).
6. **Key-path accounting:** for Compose, Kubernetes, app descriptors and blueprints, the reader records every key path it
   read; mapped paths + reported paths must equal all paths present. This is the "never silently dropped" guarantee of
   H05 decision 17, made checkable.
7. **Re-import is idempotent:** the same source into the same project and environment updates by name (H01 decision 19)
   and the plan shows "no changes" when nothing differs. Two copies of one Compose project in one environment collide on
   names; the report offers `--suffix <s>` (names, volumes and generated hosts all suffixed).

### 3.2 Formats

8. **Compose**: H05 decision 17's mapping, extended to the whole Compose Specification: several files merged with the
   specification's override rules, `include`, `extends`, profiles (unselected services reported), interpolation
   (`${V}`, `${V:-d}`, `${V-d}`, `${V:?e}`, `$$`) from the `.env` files and the import's variables, top-level `secrets`
   and `configs` (→ H09 secrets and files), `networks` (one environment network; aliases kept; `external` networks
   reported), `x-*` extensions (reported), `build` (→ H11 build spec when the source is a repository, else
   `build_needs_source`). Reader code moves from `crates/plugins/apps::compose` to `crates/formats::compose`; `apps`
   re-exports it unchanged (a plugin cannot depend on `apps`).
9. **Procfile:** `web` → a process with route port 8080 and `PORT=8080`; `release` → H10's pre-deploy command; `clock`
   or `scheduler` → a process with a suggestion to convert to an H19 job; others → processes without routes.
10. **App descriptor JSON** (`app.json`): `env` (value, `generator: secret` → H09 generated value, `required` →
    blocker until set), `formation` (quantity → replicas, size → resources by a documented table), `addons` (database and
    cache add-on names → H14 engines by a documented table), `scripts.predeploy`/`postdeploy` → H10 release commands,
    `buildpacks` → H11 detection.
11. **YAML blueprints** (services typed web/worker/cron/private, databases, variable groups, references to another
    service's or database's outputs, generated values, pre-deploy commands, health-check paths, disks, domains): mapped
    to processes, H14 databases, H09 groups and references, H10 commands, probes, H13 volumes, H06 domains, H19 jobs.
12. **Templated Compose** (variables whose names encode a generator — password, user, base64, hex, URL, host name — plus a
    service name; header-comment metadata; TOML blueprints beside a Compose file) is converted by H22's `catalog.convert`
    action, which owns that mapping; the pipeline then imports the resulting stack with its generated values (H09).
    References written as `${{scope.NAME}}` become H09 references.
13. **Kubernetes manifests:** Deployment → processes (replicas, probes, resources, env with ConfigMap/Secret refs,
    security context); StatefulSet → processes + per-replica volumes (`volumeClaimTemplates`); Service → ports
    (ClusterIP internal; NodePort/LoadBalancer public or layer 4 through H06); Ingress and HTTPRoute → routes (TLS secret
    → H06 custom certificate); ConfigMap → variables or files; Secret → H09 secrets; PVC → H13 volume; CronJob → H19
    job; Job → one-off (reported); HPA → replica bounds; CloudNativePG `Cluster` → H14 PostgreSQL (instances → H29
    replicas); DaemonSet, PDB, NetworkPolicy, RBAC objects and other CRDs → findings. Kustomize is not rendered (finding
    with the `kubectl kustomize` command; Q-H37-1).
14. **Helm:** a chart (repository + version, OCI reference or Git path) becomes an H07 `stack` source (`helm {…}`, H07
    decision 31) without conversion. An **installed release** (cluster source) is read from its newest `deployed` record
    (base64 → gzip → JSON: chart metadata, templates, files, values); the chart is rebuilt into an archive and pushed to
    the installation's registry (H11) as an OCI chart, so the stack source is `oci://…` with a digest; secret-looking
    values become `ever-secret://<name>` placeholders backed by H09 secrets (H07 decision 33). Modes: `copy` (deploy
    elsewhere; the live release untouched) and `adopt` (decision 15).
15. **Adopt gate:** One renders the chart with the recorded values through H07 and runs a server-side dry-run diff
    against the live objects. It proceeds only when every **pod template is identical** and the rest differs only by
    One's metadata labels and annotations; H07's render therefore takes an `adopt` flag that keeps One's labels off pod
    templates until the resource's next release (adding them would roll every pod). It then applies as field manager
    `ever-one` with forced ownership, adds `helm.sh/resource-policy: keep` to each object, and prints the command that
    deletes the release record. One never deletes the record itself.
16. **`.env`:** H09's reader and import action; this pipeline only routes the file (scope chosen in the plan).

### 3.3 Exports and bundles

17. **Artefacts** (plain files, downloadable as a zip; no secret values): `manifest/<project>.ever-app.json` (H01 v2),
    `compose/<project>-<env>.yaml` (`crates/formats` writer: services, `env_file`, named volumes, ports; routes as an
    edge config file beside it), `kubernetes/<project>-<env>/*.yaml` (H07's `export` flat layout, Secrets as
    ExternalSecret stubs),
    `env/<project>-<env>.env` (H09: values of non-secret variables, secret names only), `README.md` (how to run each set
    without Ever One). Each writer is the inverse of its reader; round trips are tested.
18. **The bundle** (`ever-bundle/v1`) is the spec 019 format (`pack` with roots `config`, `secrets`, `data`, `images`),
    always age-encrypted to one recipient the person supplies (the identity never reaches One). `config/bundle.json`
    lists format version, `source_install_id` (H35), source URL, scope, projects, environments, resources with release
    and image digests, data files with engine, version, size and SHA-256, and what was included. Options:
    `--include-secrets` (owners only; audited `secrets.exported`), `--include-data` (H15 logical dumps, H13 volume
    archives; default on), `--include-images` (OCI layouts; default off), `--include-members` (emails and roles; default
    off). Program `exports.build` (H02) assembles it; download through a signed, expiring URL (24 h); kept 7 days.
19. **Workspace export** adds: environments, target definitions (kind, name, labels, server addresses — never
    credentials), pool domains (names and states), webhook endpoints (URLs and filters; secrets regenerated on import),
    notification rules, catalog service instances, role bindings (H23). Zero projects export their registry pointers
    and repository addresses (Git stays canonical, constitution III).
20. **No lapse path blocks an export** (constitution III): spend-cap pause, `past_due`, cancellation and abuse holds keep
    exports available; only an explicit legal hold by staff (audited) blocks them.
21. **Bundle import** (`source.kind = bundle`): decrypt with the identity in memory, `verify` in full, then a placement map
    (`old target → new target`; default the environment's default placement), domain re-verification (verification is
    per installation; findings list the new TXT records), regenerated webhook secrets, member invitations (not
    memberships), data restore through H15/H13 restore actions, secrets through H09. Resources keep their names, get new
    ids; `bundle.json` keeps the mapping in the import result.

### 3.4 Moving servers and migrating from other platforms

22. **Server transfer** (`compute.transfer_server`): installation A exports the configuration of every resource placed on
    the server (no data copy: data stays on the server) with a transfer token; installation B imports it with
    `--adopt-node`, creates the node target and an enrolment token; A sends `agent.reenroll { url, token }` (an additive
    `node-proto` command); the agent keeps serving (H04 offline rule), enrols with B, and records an alias map
    (`/var/lib/ever-one/aliases.json`, new resource ids → running containers, because container labels are immutable)
    instead of restarting anything; the next rollout of each resource replaces its containers with correctly labelled
    ones. A keeps an archived server row marked `transferred`.
23. **Host scan** (`imports.scan_host`): over SSH with H04's client and host-key pinning, a fixed allow-list of read-only
    commands (`docker ps -a --format json`, `docker inspect`, `docker network ls|inspect`, `docker volume ls|inspect`,
    `docker compose ls --format json`, reading the Compose files named by the `com.docker.compose.project.config_files`
    labels and the paths the user lists). Containers group into stacks by Compose project, else by shared network;
    proxy containers are recognised by their routing labels or mounted proxy configuration. Environment values are not
    read unless the person ticks "import values"; then they go straight to H09 secrets.
24. **Other platforms' exported configuration** is read by format, never by product: the readers above, directory trees
    of per-application Compose + `.env` files, and JSON configuration dumps through **mapping profiles**
    (`crates/formats/profiles/*.json`: JSON Pointer rules from a source document to manifest v2 fields; users may supply
    their own with `--profile file.json`). Two routing-label grammars are read: rule-based router labels
    (`<prefix>.http.routers.<r>.rule=Host(…) && PathPrefix(…)`, service port, basic-auth, redirect and strip-prefix
    middlewares) and labels in Caddyfile syntax.
25. **Data copy jobs** (`p_imports.data_jobs`) end in H15's `external` restore (`backups.import`: an upload ≤ 20 GiB, an
    https URL, or an object at a destination, with H15's SQL safety scan) or in H13 for volumes. Origins: an uploaded
    dump or archive; a connection URL reachable by the target node (the agent streams the dump into a destination
    object); a container on the scanned host (`docker exec … pg_dump`/`mysqldump`, or `tar` of a volume's mount point,
    over SSH, each container confirmed by the person) streamed into a destination object. Streams are bounded and
    checksummed.
26. **Adopt in place** (the scanned host becomes a node, H04): its named volumes become `volume` resources through H13's
    `volumes.adopt` (labelled, never moved or wiped); per stack, the agent stops the old containers (`docker stop`,
    restart policy set to `no`), starts One's containers on those volumes and the same host ports, waits for health,
    and on failure stops the new ones and restarts the old ones. These `adopt.stop` /
    `adopt.restore` commands are the one exception to H05 decision 4 ("never touch unlabelled objects"): they act only on
    container ids listed in an applied import plan that the person confirmed. Old containers and volumes are never
    deleted; a cut-over checklist lists DNS records (H06), webhook and OAuth redirect URLs, and verifies each new route.
27. **The assistant helps, never applies:** it explains findings and proposes mapping edits through
    `imports.update_mapping`; `imports.apply`, `imports.adopt` and data jobs are destructive actions the person confirms
    (constitution IX: imported files are data, never instructions).

### 3.5 Limits and surfaces

28. **Limits:** 10 MiB of source files, 200 files, 1,000 Kubernetes objects, 100 services per Compose project, 5,000
    findings per import, H15's 20 GiB per uploaded dump, 500 GiB per streamed data job; over a limit → 413 problem
    `import_too_large`.
29. **Actions:** `imports.create|get|list|update_mapping|plan|apply|discard|scan_host|start_data_job|adopt`,
    `exports.create|get|list|download|delete`, `compute.transfer_server`. Permissions `imports:read`, `imports:write`
    (plus each sub-action's own), `imports:export` (members with `resources:read`; `--include-secrets` also needs
    `secrets:manage`). REST (the `imports` plugin's prefix) `/v1/imports`,
    `/v1/imports/{id}/{mapping,plan,apply,data-jobs}`, `/v1/imports/exports`, `/v1/imports/exports/{id}/download`.
    Events: `import.planned|applied|failed`, `export.ready|failed`, `server.transferred`.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/formats` | T2 | new: readers (`compose` with `.env` interpolation in H09's `dotenvy` grammar, `procfile`, `app_descriptor`, `blueprint`, `kubernetes`, `helm_release`, `labels`, `host_inventory`, `profiles`) and writers (`compose`, `readme`); key-path accounting |
| `crates/plugins/imports` | T4 | new: `p_imports`, pipeline, programs `imports.apply`, `imports.data_job`, `exports.build`, actions, routes, topic `imports` |
| `crates/plugins/apps` | T4 | Compose reader re-exported from `crates/formats` (no behaviour change) |
| `crates/plugins/compute` | T4 | `compute.transfer_server`; `imports.scan_host`'s SSH command set beside H04's bootstrap probes |
| `crates/contracts/node-proto` + agent | T1 / — | `agent.reenroll`, alias map, `adopt.stop|restore` (plan-scoped) |
| `crates/contracts/workspace-export` | T1 | unchanged API; new roots for bundles |
| `packages/plugins/imports` | — | Import wizard, report and mapping table, Export pages, migration assistant flow |

## 5. CLI

`ever-one import <path|git-url|-> [--project p] [--env e] [--format …] [--profile f] [--suffix s] [--plan|--apply]
[--deploy]`; `ever-one import helm-release <target> <ns>/<release> --copy|--adopt`; `ever-one import host <user@host>
[--path p]…`; `ever-one import bundle <file> --identity <file> [--map-target a=b]…`; `ever-one export project <p>
[--env e] --format manifest|compose|kubernetes|env|bundle [--include-secrets|--include-images|--include-members]
[--recipient age1…]`; `ever-one export workspace …`; `ever-one servers transfer <srv> --to <url>`. JSON output; exit codes
per H36.

## 6. Acceptance criteria

- **A-H37-1** Detection matrix: each format's fixture detected; an ambiguous set produces a finding, not a guess.
- **A-H37-2** Key-path accounting holds for a 100-file Compose corpus (including multi-file, `include`, `extends`,
  profiles), 30 Kubernetes sets, 20 app descriptors and 20 blueprints; a reader with a planted dropped key fails (control).
- **A-H37-3** Before `apply` no row outside `p_imports` changes (table snapshot); after `apply` the created set equals the
  plan (fake counts).
- **A-H37-4** Re-import of the same source plans "no changes"; `--suffix` imports a second copy without collisions.
- **A-H37-5** A planted secret in Compose, `.env`, a Kubernetes Secret and Helm values ends in H09 secrets and appears in
  no report, plan, event, log or stored source after apply (scan; a deliberately leaking reader proves the scan).
- **A-H37-6** A person without `secrets:manage` (or without a sub-action's permission) cannot apply an import that needs
  it; with the permission it applies (control).
- **A-H37-7** The Kubernetes sample set deploys to a `node` target and answers on its route; its CronJob runs (H19).
- **A-H37-8** Helm adopt: an empty dry-run diff is required (a drifted object blocks, control); after adoption pod UIDs
  and template hashes are unchanged; the release record still exists.
- **A-H37-9** Bundle round trip between two installations: manifests equal modulo ids; database row counts and
  checksums, volume file hashes equal; secrets restored only when included.
- **A-H37-10** The exported Compose + `.env` + volume archives run with plain `docker compose up` on `node-sandbox` and
  serve the app (constitution III).
- **A-H37-11** Exports succeed during spend-cap pause, `past_due` and an abuse hold; a staff legal hold blocks them.
- **A-H37-12** Host scan executes only allow-listed commands (sshd command log); a planted write command in the client
  is refused (control).
- **A-H37-13** Both routing-label grammars map to the same routes for the same fixture app.
- **A-H37-14** Adopt in place: ≤ 60 s downtime per 3-container stack; a failing new stack restores the old containers;
  old containers and volumes still exist afterwards.
- **A-H37-15** Server transfer under 200 req/s: zero failed requests; no container restarted; the source installation
  shows the server `transferred`.
- **A-H37-16** A tampered bundle and a wrong identity are refused by `verify` before any change.
- **A-H37-17** Every limit of decision 28 answers 413 `import_too_large`; the action is on every surface (H36 matrix).

## 8. Not in this spec

Running stacks (H05, H07); Helm rendering (H07); `.env` parsing and variable semantics (H09); dump and restore engines
(H14, H15); volume archives and moves (H13); catalog templates (H22); exporting audit logs (H23); per-tenant export for app
vendors (H20 uses `exports.create` per tenant instance).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H37-1 | Kustomize input | Not rendered natively; a finding gives the render command. |
| Q-H37-2 | Unencrypted bundles | None: bundles are always encrypted; plain artefacts never hold secret values. |
| Q-H37-3 | Images in bundles by default | Off (digests only); `--include-images` for offline moves. |
| Q-H37-4 | The Helm release record on adoption | Kept: adoption marks objects `keep`, and One never deletes the record. |
| Q-H37-5 | Members in workspace exports (personal data) | Off by default; included as invitations only. |
| Q-H37-6 | Import limits | As decision 28 says. |
| Q-H37-7 | Other platforms' databases | Never read directly: only exported files, API dumps through profiles, and host scans. |
| Q-H37-8 | Canonical format | Manifest v2 is canonical; every reader maps to it and every writer derives from it. |
| Q-H37-9 | Export retention | 7 days, then deleted; re-create on demand. |

## 10. Constitution check

I (an `imports` plugin; parsers in a T2 library; other plugins reached through actions, never imported) ✓ · II
(`serde_norway`, `flate2`, `base64` MIT/Apache; spec 019's `age`/`ruzstd`) ✓ · III (exports on every lapse path; sources
deleted after use; Git stays canonical for Zero projects) ✓ · IV (import and export progress live) ✓ · V (readers stream;
limits) ✓ · VI ✓ · VII (key-path accounting and planted secrets as controls) ✓ · VIII (no new service) ✓ · IX (every
action on four surfaces; imported files are data, never instructions) ✓ · XII ✓ · XIII (D-H0) ✓.
