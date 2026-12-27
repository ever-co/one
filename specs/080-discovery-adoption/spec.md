# Spec H59: Discovery and adoption in place — connect anything that already runs, see what is there, and manage it without changing it

**Parents:** [H01](../022-resource-model/spec.md), [H03](../024-compute-targets/spec.md), [H04](../025-node-agent/spec.md),
[H05](../026-node-runtime/spec.md), [H07](../028-kubernetes-targets/spec.md), [H16](../037-observability/spec.md),
[H17](../038-notifications/spec.md), [H25](../046-console-ux/spec.md), [H27](../048-cloud-providers/spec.md),
[H37](../058-import-export/spec.md), [H48](../069-developer-experience/spec.md); the H59 row of the [README](../hosting/README.md).

---

## 1. What this adds

Without H59, Ever One runs only what it deployed: a person who already has servers, a cluster or an account full of
running things has to redeploy them through One before One is of any use, and the only bridge is a migration
assistant (H37, H48 decision 50). H59 turns that around: **Ever One starts from what already
runs.** Connect a place, and within a minute One shows what is there; adopt what is yours and operate it where it
is. Nothing is restarted, relabelled or rewritten to get there.

| Piece | Where |
|---|---|
| **The discovery contract**: the inventory format (items with stable keys, facts, links, roles, notes, fingerprints), item kinds, the probe seam, the source seam, adoption verbs and effects, redaction | new `crates/contracts/discovery` (T1) |
| **Probes**: what the node agent reads on a host. One crate per family, composed at build time | new T2 crates `crates/probes/engine`, `host`, `web`, `roles`; `crates/discovery-scan` (the runner) |
| **The `inventory.scan` node command** and `ever-node inventory` (scan this machine without connecting it) | `crates/runner-agent` (one module), `crates/node`, `crates/server` (composition) |
| **The `discovery` plugin**: scans, the current inventory per source, comparison of scans, events, adoption records, actions | new plugin `crates/plugins/discovery`, schema `p_discovery` |
| **Sources**: servers that run the agent; a fixture source for tests and demos; attached Kubernetes clusters; connected accounts (H60) | new plugins `discovery-node`, `discovery-fake`; the `kubernetes` plugin registers a source |
| **Operating an adopted item in place** (status, logs, start, stop, restart, reload, exec) through an alias map One signs | `node-proto` `adopted.*` (additive), agent module `adopted` |
| **Console**: "Found on …" as the first screen after connecting, the adopt flow, the map of what talks to what | new `packages/plugins/discovery`; an addition to H25 |

## 2. User scenarios

1. **A server that already runs things (P1).** A person pastes the connect command on a server that
   runs a Compose project (app, database, cache), a reverse proxy with three sites and certificates, two services of
   the service manager and a crontab. Within 60 s of the agent's first link the console shows all of it, grouped by
   what each thing is for, with which site reaches which service and which ports are open to the internet. Nothing
   on the server was created, changed or restarted. *Test:* `node-sandbox` fixture host; an inventory of files,
   containers and unit states before and after is equal (control: a managed deploy does change it).
2. **Adopt and operate (P1).** The person ticks the Compose project and one service and presses Adopt.
   The plan says "nothing on the server changes"; after confirming, both are resources of a project with status,
   logs and Restart. Pressing Restart restarts exactly that service. *Test:* container ids and unit start times of
   everything else are unchanged; an item that was not adopted refuses every verb (control).
3. **Try before connecting (P1).** `ever-node inventory` on any Linux machine prints what a scan would report, as a
   table or JSON, without an account and without sending anything. *Test:* no socket is opened (sandbox with no
   network).
4. **Things change (P1).** A new container appears, a certificate comes within 21 days of expiry, a service
   disappears: the next scan records `found`, a note, `gone`; subscribed people are told once. The first scan of a
   place tells nobody about what was already broken; it marks it "found like this". *Test:* event rows; a probe that
   failed or was skipped never makes its items `gone` (control).
5. **A cluster (P2).** An attached cluster lists its workloads, releases, routes and scheduled jobs through the same
   pages, and adopting a workload changes no pod (H07 decision 32a). *Test:* `kube-sandbox`; pod UIDs unchanged.
6. **An account (P2, H60).** A connected account at a provider lists its servers, volumes, databases, zones or app
   projects as items of the same inventory; adopting a server offers the connect command for it.
7. **Secrets stay where they are (P1).** A container started with `-e DB_PASSWORD=…`, a unit whose command line
   carries `--token …`, a crontab line with a connection URL and a proxy file with `user:pass@` are scanned. One's
   database, events and logs hold the names and never the values. *Test:* sentinel values are absent from every
   table, event, log line and API answer (controls: the names are present).

## 3. Decisions

### 3.1 Ownership and model

1. **A new contract and a new plugin.** `crates/contracts/discovery` holds every type two sides share; the plugin
   `discovery` (ids `scn_` scan, `dsi_` item, `adp_` adoption; permission tokens `discovery:read|scan|adopt|operate`)
   owns storage, comparison, adoption and surfaces, and depends on no plugin. It **takes over** the node command
   `inventory.scan` (reserved by H48 decision 50, which now reads this spec's inventory) and is the reader behind
   H37 decision 23's host scan; H37 keeps the conversion of an adopted item into a fully managed one
   (`adopt.stop|restore`), H27 decision 26 keeps provider-level control of adopted servers.
2. **Three steps, in this order, everywhere: connect, discover, adopt.** The first screen after connecting any place
   is what was found there (an addition to H25). Deploying something new is the second thing a person does, not the
   first.
3. **A scan only reads.** Probes and sources are read-only by contract (`DiscoverySource::scan`, `Probe`): nothing
   is created, changed, labelled or restarted at the place, no program found there is ever executed, and no private
   key is read.
4. **The inventory** (`Inventory`, schema 1): items with a **stable key** (`<kind>:<native name>`), a kind, a name,
   a state (`running|stopped|failed|unknown`), `attrs` (configuration facts only: no measurements, so they change
   only when the thing changed), links to other items (`part_of`, `owned_by`, `routes_to`, `secured_by`, `mounts`,
   `joins`, `starts`, `served_by`), a role (class, product, version, confidence), notes (codes, not sentences), and a
   **fingerprint** over the facts. One report per probe (`ok|skipped|failed|timed_out`). At most 5,000 items, 32 KiB
   of facts per item; the platform validates every bound and recomputes every fingerprint (the sender is a machine
   One does not control).
5. **Names, never values** (constitution III). An environment entry becomes its name and whether the name looks
   like a secret; a command line loses the values of credential-like options and the user-info part of URLs; label
   values are kept only for an allow-list of prefixes. This happens in the probe, before an item exists
   (`redact`), so a value cannot reach the wire.
6. **Item kinds are an open registry** (`ItemKinds` slot). Built in: `container`, `stack`, `unit`, `process`,
   `listener`, `site`, `certificate`, `schedule`, `volume`, `network`, `database`. A plugin registers the kinds its
   source reports (`k8s.workload`, `cloud.server`, …) with their words, summary facts, whether they can be adopted
   and which verbs they answer to. An item of an unregistered kind is kept, shown under its id, and cannot be
   adopted.

### 3.2 Probes on a node

7. **A probe reads one thing; a refiner connects things; a binary composes the set.** `Probe::scan(&Host)` returns
   items or a skip ("not on this host"); `Refiner::refine(&mut items)` sees every probe's items together.
   Probe families are crates; the agent binaries compose them behind cargo features, so a build without a family
   ships none of it, and anyone can add a family as a crate without touching another.
8. **The standard set (v1):**
   `engine` (containers, named volumes, networks of any engine with the common API socket; image and digest,
   restart policy, published ports, mounts, networks, health check, variable names), `stacks` (Compose projects from
   labels), `routes.labels` (routes declared in container labels, both common grammars), `units` (services of the
   service manager, with origin: made here or from a package; OS plumbing filtered), `listeners` (TCP **and UDP**
   sockets, owner process, and the owning unit or container read from the control-group path), `schedules`
   (crontabs, periodic script directories, locally made timers), `processes` (programs kept alive by a process
   manager, from the manager's own files), `sites.nginx`, `sites.caddy`, `sites.apache` (virtual hosts, listeners,
   upstreams with named groups resolved, document roots, redirects, raw TCP forwards), `certificates` (those the
   sites use and those under the usual ACME directory: names, issuer, validity, renewal method), and the refiners
   `owners` (port → container by published port or control group), `routes` (site → listener → what holds it),
   `roles` (a signature table), `databases` (a `database` item for every recognised engine), `notes`.
9. **Files and one socket, nothing else.** Probes read the host's files under a root (`/`, or where the agent's
   packaging mounts the host read-only) and the engine's API socket. Symbolic links resolve inside that root. No
   probe runs a program, needs a debugging privilege or opens a network connection. What files cannot tell is left
   out and said so (a file-only scan cannot see that a unit *failed*; the agent's status channel adds that later).
10. **A scan has a budget** (default 20 s, per-probe timeouts inside it) and runs at low priority. A probe that is
    slow or fails is reported as such and the others' items stand.
11. **Roles come from a signature table**, data not code: program names, image names and default ports map to a class
    (`app`, `database`, `cache`, `queue`, `proxy`, `web`, `mail`, `monitoring`, `storage`, `tunnel`, `search`,
    `system`), a product and a confidence. Something that listens and matches nothing stays in the inventory as an
    open port with what is known about its owner, including "its process is not visible".
12. **Notes are codes** with data, worded by the surface that shows them: `restart.none` (running, will not come
    back after a reboot), `port.public` (reachable beyond the machine; critical for a database or cache),
    `certificate.expiring` (≤ 21 days) and `certificate.expired`, `binary.deleted` (the program on disk was replaced
    or removed since it started), `manager.observe_only`, `stack.degraded`, `backup.unknown` (a database nobody is
    known to back up), `found.failed` (already failing when One first looked).
13. **When scans run:** at the agent's first link, then every 15 minutes (policy per workspace or source: 1 minute to
    24 hours, or off), and on demand. The agent sends an inventory only when the set of fingerprints differs from the
    one it last delivered; otherwise a one-line "unchanged". Engine events as a trigger for near-real-time changes
    are a later step.

### 3.3 Sources

14. **A source is a kind of place**: `DiscoverySource` lists the places of its kind a workspace has, scans one, says
    which verbs it can carry out in place for an item kind, and carries them out. Providers are plugins that register
    into the `Sources` slot: **`discovery-node`** (servers with the agent: resolves the target through
    `TargetDirectory`, sends `inventory.scan` over its link), **`discovery-fake`** (fixture inventories for tests,
    demos and the e2e suite: the second provider constitution I asks for), the **`kubernetes`** plugin (workloads,
    releases, routes, scheduled jobs, claims and operator-run databases of an attached cluster, from H07's
    discovery), and **`account.<provider>`** plugins (H60).
15. **The source proves the place belongs to the workspace**; the `discovery` plugin validates what comes back and
    stores it. No surface hands a person's input to a source unchecked.

### 3.4 Storage, comparison, events

16. **Tables** (`p_discovery`): `scans` (who asked, when, probe reports, counts; 30 kept per source), `items` (the
    current inventory per workspace + source + key: facts, fingerprint, role, notes, `first_seen`, `last_seen`,
    `gone_at`), `item_events` (`found|changed|gone|back` with the names of the facts that changed; kept 90 days),
    `adoptions`.
17. **Comparison on ingest.** New key → `found`; other fingerprint → `changed`; a key missing from two consecutive
    scans in which the probe that reported it ran `ok` → `gone` (a probe that was skipped, failed or timed out never
    makes its items gone); a gone key seen again → `back`. The first scan of a source records everything as `found`
    with `first_scan` set: no notification is sent for it, and failing things get the note `found.failed`.
18. **Events** leave through the outbox in the ingest transaction: `discovery.scan.finished`,
    `discovery.item.found|changed|gone|back`, `discovery.adopted|released`; topic `discovery:<workspace id>`. H17
    lists them in its catalogue; H16's timeline shows them.
19. **Identity follows names.** A container recreated under the same name is the same item; a renamed unit is a new
    one. Adoptions are keyed by source and item key, so they survive rescans, agent reinstalls and recreated
    containers.

### 3.5 Adoption

20. **Three states of a found thing.** *Observed*: every item is visible, read-only, the moment it is found.
    *Adopted* (this spec): a record on One's side that says "this is ours": it becomes a resource and answers verbs
    in place; **effect: none**. *Converted* (H37): One redeploys it as a fully managed resource; that restarts it and
    is a separate, confirmed action. Adoption is authoritative in One's database, never only on the host.
21. **A plan first.** `discovery.plan` answers, per chosen item: the name it gets, what changes at the place
    (nothing), which verbs it will answer to at this source, which items come with it (a stack's containers), and the
    notes to read first. `discovery.adopt` applies a plan the person saw. Many items can be adopted at once.
22. **An adopted item is a resource** of kind `adopted` (H01's kind registry and `Resources` slot) in the project and
    environment the person picks (default: project "Imported", environment `production`), whose spec is the
    reference `{ source kind, source id, item key }`. Its page shows the inventory facts, links, notes, state and
    history, and the verbs as buttons.
23. **Verbs in place** (`status`, `logs`, `start`, `stop`, `restart`, `reload`, `exec`, later `backup`) are carried
    out by the source. On a node they are agent commands `adopted.<verb>` and the agent acts **only on objects named
    in an alias map that One signed** for that node (resource id → container name, unit name, stack): the second
    exception to H05 decision 4 beside H37's, under H04 decision 14's rule. Every other object is refused. Each act
    is audited on One and on the host with who asked and through which surface (H52 provenance).
24. **Observe-only managers.** Something started by hand or by a manager One has no adapter for can be adopted for
    status, notes and history; the plan says which verbs are missing and why.
25. **Release** undoes an adoption: the record and the resource go, the alias entry goes, nothing at the place
    changes, history stays.
26. **Changing an adopted thing** (a new image, a new commit, an edited configuration) is not a verb: it is a
    workflow (H61) or a conversion (H37).

### 3.6 Surfaces (constitution IX)

27. **Actions:** `discovery.sources`, `discovery.scan`, `discovery.scans.list|get`, `discovery.items.list|get`,
    `discovery.plan`, `discovery.adopt`, `discovery.release`, `discovery.act`. REST under `/v1/discovery/…`; CLI
    `ever-one discover [<source>] [--json]`, `ever-one adopt <item>…`, `ever-one adopted <verb> <resource>`; MCP
    tools of the same names (read tools in the read-only preset); `ever-node inventory [--json]` locally.
28. **Console** (plugin `discovery`): the page "Found on <place>" with groups Apps, Databases and caches, Sites,
    Schedules, Open ports, Everything else; per item its state, role, the two summary facts of its kind and its
    notes; select and Adopt with the plan as a sheet; the **map** (sites → services → databases, drawn from links);
    the history of a source. The same component renders a server, a cluster and an account.
29. **Limits:** 5,000 items per source, one on-demand scan per source per 10 s, 30 scans and 90 days of item events
    kept, 200 adoptions per request.

## 4. Plugin and crate surface

| Crate | Tier | What |
|---|---|---|
| `crates/contracts/discovery` | T1 | `inventory`, `kinds` (`ItemKinds`), `probe` (`Host`, `Probe`, `Refiner`, `ProbeSet`, `Scanner`, `ScanRequest`), `source` (`DiscoverySource`, `Sources`), `adopt` (`Verb`, `Effect`, `AdoptionPlan`, `Action`), `redact` |
| `crates/probes/engine` | T2 | `EngineApi`, `EngineProbe`, refiners `Stacks`, `LabelRoutes` |
| `crates/probes/host` | T2 | probes `Units`, `Listeners`, `Schedules`, `Managed` |
| `crates/probes/web` | T2 | probes `sites.nginx`, `sites.caddy`, `sites.apache`, `certificates` |
| `crates/probes/roles` | T2 | refiners `owners`, `routes`, `roles`, `databases`, `notes`; the signature table |
| `crates/discovery-scan` | T2 | `StandardScanner` (budget, timeouts, reports), `standard()` behind one feature per family |
| `crates/runner-agent` | T2 | module `inventory`: the `inventory.scan` handler over any `Scanner`; later `adopted` |
| `crates/plugins/discovery` | T4 | the plugin |
| `crates/plugins/discovery-node`, `discovery-fake` | T4 | sources |
| `packages/plugins/discovery` | — | console half |

## 5. Surfaces

REST: `GET /v1/discovery/sources`, `POST /v1/discovery/scans`, `GET /v1/discovery/scans[/{id}]`,
`GET /v1/discovery/items[/{id}]` (filters: `source`, `kind`, `class`, `state`, `adopted`, `gone`),
`POST /v1/discovery/plans`, `POST /v1/discovery/adoptions`, `DELETE /v1/discovery/adoptions/{id}`,
`POST /v1/discovery/adoptions/{id}/actions`. Topic `discovery:<workspace>`.

## 6. Acceptance criteria

- **A-H59-1** The inventory contract: keys stable and printable; fingerprints follow facts only; `assemble` merges
  reports of one key and drops dangling links; `validate` refuses every out-of-bounds shape and recomputes
  fingerprints; sparse inventories of older senders read.
- **A-H59-2** No value leaves: for each of environment entries, command lines, URLs, label values and private keys a
  sentinel in a fixture is absent from every serialized item, with a control that the name is present.
- **A-H59-3** Each probe reports the items and facts §3.2 lists from fixtures, skips when its subject is absent,
  and never writes, executes or connects (fixture directory unchanged byte for byte; no child process).
- **A-H59-4** The standard scan of the fixture host yields the map of scenario 1: each site routed to its service,
  each port owned, roles set, notes raised; total time under the budget; a probe made to time out is reported and
  the rest stands.
- **A-H59-5** `inventory.scan` over the link returns a valid inventory; an agent without the command answers
  `unsupported` and the source says so; `ever-node inventory` opens no socket.
- **A-H59-6** Ingest: found, changed (with the changed facts' names), gone only after two `ok` scans of the
  reporting probe (control: a skipped probe), back; the first scan notifies nobody.
- **A-H59-7** Tenancy: a source of another workspace is 404 for scan, items, plan, adopt and act.
- **A-H59-8** Adopt changes nothing at the place (scenario 1's before/after inventory) and survives a rescan, an
  agent reinstall and a recreated container.
- **A-H59-9** A verb acts on exactly the adopted object; an object that is not in the signed alias map is refused
  by the agent (control: the adopted one succeeds); each act is audited with provenance.
- **A-H59-10** Release leaves the place untouched and removes the resource; history remains.
- **A-H59-11** With the `discovery` plugins off the build is green and the console ships no byte of them.
- **A-H59-12** The console's Found page renders a server, a cluster and an account fixture with the same component;
  light and dark; 1470×695 and 390 px.

## 8. Not in this spec

Converting an adopted item into a managed one, data copy, cut-over (H37); provider accounts and importers of
platform projects (H60); workflows on adopted things: deploy, back up, check, roll back (H61); firewall rules and the
per-port exposure verdict (H30; H59 only reports listeners and their scope); backups of adopted databases (H15,
through `Verb::Backup` when it is built); native release steps on a host (H62).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H59-1 | Scan period by default | 15 minutes; no engine events in v1. |
| Q-H59-2 | Adopted items in node-hours under management (H24) | The node counts (it runs the agent); adopted items add nothing. |
| Q-H59-3 | Containers a scan reports | Every container; One's own are flagged `managed` and hidden from "to adopt". |
| Q-H59-4 | Label values a scan keeps | Compose, the two route grammars and the OCI image annotations; every other label by name only. |
| Q-H59-5 | `exec` in an adopted container | It needs `discovery:operate` and is audited; protected environments (H23) add approval. |
| Q-H59-6 | Agent packaging on a person's own servers | The static binary by default (files and service manager are fully visible); nodes One provisions keep the container packaging (plan §6). |
| Q-H59-7 | Windows and macOS hosts | Not in v1; the probe seam allows them (H55). |

## 10. Constitution check

I (everything a plugin: contract + probe crates + source plugins; two providers of the source seam; off = zero
bytes) ✓ · II (std, serde, the workspace's existing permissive crates) ✓ · III (addresses, not content: names never
values; adoption touches only platform rows; release leaves no trace) ✓ · IV (events through the outbox; the page is
live and works with the stream down) ✓ · V (scan budget; ingest in one statement per item batch; lists paginated) ✓ ·
VI (spec first; this file) ✓ · VII (fixtures as directories; a control per absence; sandbox before/after
inventories) ✓ · VIII (`docker compose up` unchanged) ✓ · IX (action layer → REST, CLI, MCP, console) ✓.
