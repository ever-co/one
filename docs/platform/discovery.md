# Discovery

How Ever One finds what already runs on a server or an attached Kubernetes cluster, and adopts it
where it is. This page describes what the build contains today: the read-only scan of a node and
the command that runs it, a workspace's servers as places to scan (scanned when their agent first
links), attached clusters as places to scan, the actions under `/v1/discovery` with their
command-line and MCP forms, adopted things as resources of a project, operating an adopted
thing where it runs, from the API down to the node's commands, and the console's pages (see "In
the console"). Spec 080 still adds more sources, such as
accounts.

## What a scan is

A scan is a read-only look at a machine. It answers with an **inventory**: a list of items, each
with a stable key, a kind, a state, facts about how it is set up, links to other items, what it is
for, and notes about what a person should read first.

A scan creates, changes, labels and restarts nothing. It reads the machine's own files and the
container engine's API socket; it never runs a program it found and never reads a private key.

| Found | From | Facts |
|---|---|---|
| Containers, named volumes, networks | the engine's API socket | image and its id, restart policy, published ports, mounts, networks, health check, names of variables |
| Stacks | the Compose labels of containers | services, working directory, files |
| Routes declared in container labels | the two common label grammars | host names, paths, upstream container and port |
| Services | unit files of the service manager and their control groups | command, user, working directory, origin (made on this machine or from a package), enabled, running |
| Open ports | the kernel's socket tables, TCP and UDP | address, port, how far it is reachable, the process behind it and its unit or container |
| Schedules | crontabs, the periodic script directories, timers made on this machine | when, command, user |
| Programs under a process manager | the manager's own files | command, working directory, names of variables |
| Sites | the configuration of nginx, Caddy and Apache | names, listeners, upstreams (named groups resolved), document root, redirects, certificate |
| Certificates | the files sites use and the usual ACME directory | names, issuer, validity, renewal method |
| Databases | whatever runs them | engine, version, port, how far the port is reachable |

After the probes, refiners connect what was found: each port to the container or service that
holds it, each site to the port, service or container its upstream reaches, and each thing to a
role (`app`, `database`, `cache`, `queue`, `proxy`, `web`, `mail`, `monitoring`, `storage`,
`tunnel`, `search`, `system`) from a table of program and image names.

## Names, never values

An inventory carries names and never values. An environment entry is reported as its name and
whether the name looks like a secret. A command line keeps its shape and loses the values of
credential-like options and the user and password of any URL. That covers `--password x` and
`-password x`; `NAME=value` words and the `name=value` or `"name":value` pieces inside a word (a
query string, a form body, mount options, a JSON object) whose name looks like a secret (a
field's value that is itself an object or a list goes whole, to the bracket that closes it); the
one-letter password options of database, directory, archive and messaging clients (`-pvalue`,
`-a value`, `-w value`, `-P value`) once such a program is named in the command; the password of
`-u user:password` (a pair of numbers, a user id and a group id, stays); the value of a header
that carries a credential (`-H "Authorization: …"`, cookies, and any secret-looking header after
a header option); and the token after a `Bearer` word. A quoted value of several words goes
whole, up to the closing quote, and a quote written `\"` inside a double-quoted shell string
counts as a quote (a JSON body or a header in such a string is read like any other). It is a
best effort on text a person wrote: a credential given
as a bare argument with no option, or to a program whose one-letter options the scan does not
know, is not recognised. Label values are kept only for
Compose, route and image-annotation labels; every other label is reported by name. This happens
inside the probe, before an item exists.

## Notes

| Code | Meaning |
|---|---|
| `restart.none` | a running container has no restart policy: it will not come back after a reboot |
| `port.public` | a port listens beyond the machine and nothing proves it unreachable (critical when it belongs to a database or cache); its `exposure` says whether anything checked a firewall |
| `exposure.unread` | a cluster's Services could not be read whole with this connection and none it saw makes the database reachable, so whether it is reachable from outside is not known (info; it stands in for `port.public`) |
| `certificate.expiring`, `certificate.expired` | a certificate ends within 21 days, or has ended |
| `binary.deleted` | the program on disk was replaced or removed since the process started |
| `health.failing` | a container's own health check fails |
| `stack.degraded` | some of a stack's containers do not run |
| `workload.degraded` | some of a Kubernetes workload's replicas are not ready |
| `manager.observe_only` | started by something Ever One can watch but not control |
| `backup.unknown` | a database nobody is known to back up |
| `found.failed` | it was already failing when Ever One first looked (added by the platform, not the scan) |

### How far a port is reachable

Every listener, and every database, carries an `exposure` fact: the verdict on who can reach its
port. A database's verdict is the widest of its ports.

| `exposure` | When |
|---|---|
| `local` | it listens on a loopback address (a database: on its container's network only) |
| `private` | it listens on a private address; in a cluster, no Service publishes it outside the cluster's network (or only on a private external IP) |
| `filtered` | the server's firewall drops it for everyone |
| `restricted` | only some sources may reach it: a firewall rule's, or a load balancer's source ranges when the load balancer opens no node ports |
| `unknown` | it listens beyond the machine and nothing checked a firewall; in a cluster, see below |
| `public` | it listens beyond the machine and the server's firewall lets everyone in; in a cluster, a load balancer with an address that every source may reach, or a public external IP |

In a cluster, a database is `unknown` when it is reachable from beyond the cluster's network in a
way nothing checked: a node port, a load balancer still waiting for its address, a load balancer
whose source ranges leave a node port open on every node (it opens them unless
`allocateLoadBalancerNodePorts` is `false` and no port names a `nodePort`), a pod on the host's
network or with a host port, or an external IP that is no address. Source ranges that include
`0.0.0.0/0` or `::/0`, or that are no range, let everyone in.

`private` is written only where the scan read the Services whole: cluster-wide, or namespace by
namespace in every namespace Ever One works in, for a database in one of them. A read that stops
short of that is judged by the Services it did see. It stops short when the credential may not
list them, the list failed or was cut at 2,000, or one of those namespaces could not be read
(which leaves every namespace unread, the ones that were read too). A namespace whose list fails
this time, or that the scan's time runs out before, is one that could not be read: what the
others listed is kept, and the routes are left as they were. A public load balancer among
the Services seen makes the database `public`, a node port `unknown`, each with `port.public`.
When none of them makes it reachable and its pods are not on the host's network, it is `unknown`
for want of a read: it carries the info note `exposure.unread` instead of `port.public`, and the
scan's line says why the read fell short: `k8s.workloads.services`, or
`k8s.workloads.services.namespaced` for a read namespace by namespace.

`port.public` is written unless the verdict proves the port unreachable (`local`, `private`,
`filtered`, `restricted`): an `unknown` keeps it, worded "listens on every address; whether it is
reachable from outside was not checked". No scan reads a server's firewall, so a
port that listens beyond the machine is `unknown`. A
provider's firewall the platform cannot see is not counted: from the server's view the port is
public, and the note says that such a firewall may still block it.

A change of `exposure` alone is recorded in the item's history. It tells nobody when the verdict
first appears (after an agent upgrade), narrows, or goes from `public` to `unknown`, and the
scan's count of changes leaves it out. It is told as a change when the verdict leaves proof: from
`local`, `private`, `filtered` or `restricted` to `unknown` or `public` (a database whose Service
becomes a load balancer, say). Leaving proof for want of a read is quiet: a database that becomes
`unknown` with `exposure.unread` tells nobody, so one failed read of a cluster's Services does not
tell that every database changed. A database that leaves proof for `public` tells, whatever was
not read.

## Who is told

What a scan finds, changes, loses or finds again, what it newly notes on an item, what is adopted
or released, and a scan with too many changes to tell one by one, are in the notification
catalogue under the category `discovery`: `discovery.item.found`, `.changed`, `.gone` (a warning,
resolved when the item is `.back`), `.noted` (as severe as the note), `discovery.adopted`,
`.released` and `discovery.scan.finished`. A team's default rule "Critical anywhere" sends every
critical notice to its members in the app, so a critical note (a certificate that has ended, for
one) reaches them. No default rule sends the rest: a team that wants them adds a rule for the
category or for some of these events, with the channels it likes.

- Only members who hold `discovery:read` receive them in their inbox or by email: a notice names
  the team's containers and services. A guest does not. A chat or webhook destination receives
  whatever its rule sends it.
- A place's first scan tells nobody. It records what was already there, and marks what was already
  failing `found.failed` instead. The same holds for a probe's first look at a place that was
  scanned before: a probe that failed or was skipped on the first scan (the engine was not readable
  yet), or one that came with an agent upgrade. An item the place already knew is never a first
  look, whatever probe reports it now.
- A scan with more than 20 new items, changed items and new warning notes to tell, counted
  together, tells none of them one by one. One notice says how many there were, as severe as the
  worst of them (a warning when a warning note is among them), and links to the place. That
  notice stands for the events it counts, so a rule for `discovery.item.found`, `.changed`,
  `.noted` or `discovery.item.*`, or a preference for `found`, `changed` or `noted`, receives it.
  A rollout or a drained node that leaves sixty workloads with replicas not ready is told this
  way, in one notice instead of sixty. A critical note, a certificate's first notice that it is
  ending, what is gone and what is back are told one by one, crowd or not: a rule for
  `discovery.item.gone` alone hears of each gone (up to 200 a scan), a rule for `.noted` alone of
  each critical note and each certificate, and a `back` resolves its `gone`. Certificates issued
  together come within 21 days together, so a host whose renewal broke has each of them told in one
  scan (up to 100): email and chat group such a burst into one message, the inbox lists each. Each
  is a different certificate ending.
- A warning or critical note that is new on an item (one it did not carry at the last scan, one a
  newly found item carries, or one whose level rose, a warning that became critical) is told once,
  as severe as the note, in Ever One's own words ("shop.example: the certificate ends in 12
  days"), as `discovery.item.noted`: on its own when it is critical or a certificate's, and in a
  crowd's notice when it is another warning that a crowd counts. The same note on the same item
  told again soon after (within a day by default) is held as a repeat; one whose level rose is
  not. A certificate is noted when it first comes within 21 days of its end; each later step (14,
  7, 3, 1 and 0 days) starts workflows but tells nobody, and a certificate that jumps several
  steps between two scans steps once. Nothing is noted on a place's first scan or a probe's first
  look, which record what was already there, so a certificate that already ended soon then is
  never told; only its later steps start workflows. `port.public` is not noted yet: telling it
  starts once a server's firewall is read and proves a port `public`. A scan notes
  at most 100 notes, criticals first; the next scan notes the rest, and a certificate that stepped
  further meanwhile is noted once, at the step it is at.
- Each change is told once, by its own notice or by its scan's. A scan stores at most 200 change
  events for subscribers, notes first (at most 100, so every note a scan makes is stored), and its
  scan's notice also tells what is past them, as severe as the worst of what it counts (a warning
  when something is gone); a rule for `discovery.item.gone` receives that notice when it counts
  something gone. Only a scan in which close to 200 items went, came back or were noted gets
  there, and an item told back in that notice does not close the "gone" told before. A probe that
  was skipped or failed never makes its items gone, so it never says they are.
- One adoption request tells once per place, naming how many items it adopted there ("Adopted in
  place: shop and 2 more"). An adoption's or release's notice names who did it; once personal
  rules are routed (they are not yet), a personal rule can leave out your own.
- A notice names the item (its name, kind, class and state) and its place, and links to the place.
  It never carries what the item holds.

Digests are not there yet. Until they are, an item that keeps changing (a container that restarts
in a loop) tells each change, and a stack taken down or brought back tells each of its containers
(up to 200 a scan).

## Workflows

A workflow can start on `discovery.item.found` or `.gone` (filter `kind` and `place`), never on a
place's first scan, and on `certificate.expiring`: a certificate found on a place comes within
`days` of its end (filter `days` and `place`). `place` is the place's id as
`GET /v1/discovery/sources` lists it (`tgt_…`). `days` is one of the steps a scan notes, 21, 14,
7, 3, 1 or 0; a workflow with any other value is refused when it is saved. A value a placeholder
gives only when the workflow runs is rounded up to the next step (10 starts it at 14 days, above
21 when the certificate first comes within 21), so it never starts later than asked. With
`days: 7` it starts once, when the certificate steps to 7 days or under; without `days`, at each
step. A note
in a crowd still starts it: the crowd quiets notices, not workflows. A run knows the item, the
place, the scan, the days left and what is noted in words. A certificate that already ended
within 21 days at the place's first scan, or at a probe's first look, starts nothing then; its
later steps do. A certificate that ends while its place goes unscanned is noted
`certificate.expired`, which this trigger does not match: it starts no `days: 1` or `days: 0` run.
A certificate uploaded to the domains plugin has
that plugin's own warnings ([domains](domains.md)), not this trigger.

## Try it on a machine

```bash
ever-node inventory          # a table
ever-node inventory --json   # the inventory itself
```

The command needs no account and sends nothing anywhere. It reads the machine as the user who
runs it: run it as root to see every process behind every port. Each probe reports how it ended;
one that found nothing to read at this place says so (`skipped`: no container engine socket, no
service manager), one whose source is there but did not answer reports `failed` (a container
engine whose socket is there but that does not answer, as while it restarts, or a socket the agent
may not open, which the note says: "the agent may not open /var/run/docker.sock"), and one that
failed or ran out of time does not spoil the others. A container engine that removes its socket
while it restarts reads as not answering for one scan: the probe remembers that the socket was
there at its last scan, says it is gone since then (`failed`), and says `skipped` only when it is
still gone at the next scan.

## On a connected node

A node agent built with the probe families (the default) advertises the command `inventory.scan`.
Ever One sends it over the node's link; the answer comes back in pages of at most 512 KiB, because
a link frame is bounded. The scan has a time budget (20 seconds unless the request names another,
between 1 and 120 seconds); no probe may use more than half of it.

**Nothing changed.** Every scan stores a digest of what it found: a SHA-256 of each item's key,
fingerprint, probe and notes, in key order, taken from the inventory as Ever One stores it (text
cleaned of control characters). The next scan of the place sends that digest with its request. An
agent whose new scan, cleaned the same way, has the same digest answers `unchanged` with the
scan's header (when, how long, how each probe ended, what it carries out in place) and no items,
in a single page. Ever One then marks the stored items of the place that are not gone seen by
that scan and records the scan with its `items` count, `unchanged: true`, and nothing found,
changed, gone or back. A scan with `unchanged: true` is announced and audited like any other.
When the stored items changed between the claim and the answer, Ever One asks the place again,
without the digest; both asks fit in the time before the scan would count as abandoned.

Ever One sends the digest only when the stored items are exactly what the last scan carried: every
item that is not gone was in it, and no more. That is not the case after a probe did not finish
and its items were kept, after an inventory was cut short, or after an item was missed once. In
those cases the request names no digest and the agent sends its items. An agent that does not
know the field always sends its items. The agent keeps nothing for this. A digest detects
changes; it is not a security boundary.

The agent's packaging decides what the scan can see. As a binary on the host it sees everything
its user may read. In a container it sees the host through the read-only mount named by
`ONE_AGENT_HOST_ROOT` and the engine through `ONE_AGENT_ENGINE_SOCKET`.

### A workspace's servers as places

`GET /v1/discovery/sources` lists every server of the workspace (its node target, at most 500) as
a place of kind `node`: `online` when its agent is linked now, with its region as the detail. A
server of the platform, or of another workspace, is never listed and cannot be scanned.

When a server's agent links, the `compute` plugin publishes `compute.node_linked`. Discovery then
scans that server once, recorded as asked for by `connect`: a freshly connected server shows what
it runs without anyone pressing a button. It happens once per agent process, outside the link's
own transaction, and only for a server that was never scanned, at most once every 10 minutes (an
agent that restarts in a loop does not scan in a loop); a server deleted meanwhile is not
scanned. From then on the server is on the scan schedule (every 15 minutes by default).

### When something changes on a server

A server is also scanned soon after what runs there changed. The agent follows its container
engine's event stream (`GET /events`, filtered by the engine): a container created, started,
restarted, stopped, removed, renamed, updated, paused, unpaused or whose health changed; a network
or a volume that came or went; a container that joined or left a network. Commands run inside a
container and images are not changes, nor is anything Ever One's own builds do: their containers
(label `ever.build`) are its machinery, so the scan leaves them out and their events, and their
joining or leaving a network, say nothing. The agent says each burst of changes once, as the event
`inventory.changed` on its link, when the stream has been quiet for a second, and at most every 5
seconds while it is not. The event carries nothing: what changed is the scan's to find. While the
agent's link to Ever One is down, one such event waits to be sent, however many bursts there were.
Once the agent's writer takes it to send, the next burst is queued again, whatever becomes of that
send: at most one is in flight and one waits, and a burst said while a send hangs is never lost
with it.

Ever One then scans the server, recorded as asked for by `change`. It reads every probe, not the
engine's alone: what links a container to the services, sites and owners other probes found, and
the role it plays, is part of the container's fingerprint, so a scan of the engine alone would
report those containers changed. A server is scanned at once after its first change, then at
most once per window (the plugin setting `change_interval_seconds`, 30 by default, 1 to 3,600):
changes during a window are one more scan at its end. A storm of engine events is at most one
scan per window, and the last change is never left unscanned. A server that keeps changing waits
longer: each scan of a change that came within two windows of the server's last scan doubles its
window, up to the scan period (`scan_period_minutes`; an hour when scheduled scans are off). A
container that crashes and restarts every minute costs its server 8 scans in the first hour and 4
an hour after that, not 60. A server quiet for two windows starts again at
`change_interval_seconds`, and a change after a quiet window is always scanned at once. The window
comes back down only after a gap longer than the window itself: a change after such a gap halves
the window for each full window of the gap, down to `change_interval_seconds`, and the server
starts again at `change_interval_seconds` when its last scan is more than two of those windows
ago; otherwise the next scan doubles the window back. A server whose window reached the scan
period and that runs a job every 20 minutes (stopped a minute later) has its changes scanned at
once again. With a job every 16 minutes or more often, the window stays at the scan period, and
a change waits for it; timing alone cannot tell such a job from a slow crash loop, which keeps
its back-off.

At most a third of the database pool's connections' worth of change scans run at once, all
servers together; the others wait for their turn (a fleet that upgrades its engine at the same
minute does not take the pool). A scan of the place that is running, or an adoption of it under
way, is tried again every 5 seconds until the place is free, for at most 5 minutes (when a scan
that runs counts as abandoned). `scan_on_change: false` turns this off: Ever One then does not
even look up which server an `inventory.changed` came from, and the schedule still scans every
server.

The agent follows the stream for as long as it runs. When it cannot open it (the engine is not up
yet at boot, or restarts; its socket is not there; the agent may not open the socket; the engine
refuses the stream: too old), it tries again after 1, 2, 4, 8 and 16 seconds, then every 30
seconds, looking for the socket each time: an engine installed or started after the agent is
followed once it is up. Each attempt is one connect. The agent says the first failure of an outage
once in its log, and the stream's return once; meanwhile the server is scanned on its schedule. No
engine socket at all (a server with no container engine) is said at info, any other failure as a
warning. Opening the stream says one change, the first time too: an engine that restarts stops and
starts containers while no stream is open, and a server may have changed while its agent was not
running (a restart, an upgrade, a reboot, after which a container with no restart policy is gone),
which the first link does not scan again on a server scanned before. A stream that ends within a
minute of opening counts as a failed attempt, so one that keeps ending says its change at most
every 30 seconds. Only an agent with the engine probes built in, on a host with an engine socket
set, follows the stream.

An agent older than the platform's digest change (FNV, before SHA-256) never answers `unchanged`:
its digest never matches the one Ever One stored, so every scan comes back whole until the agent
is upgraded. That costs a full answer, never a wrong one.

## On an attached cluster

Every Kubernetes cluster a workspace attached (see `kubernetes.md`) is a place of kind
`kubernetes`, listed by `discovery.sources` and online while the cluster is active and reachable.
A scan of it makes **list calls only**, through the cluster's own pinned connection and sealed
credential: no write, no watch, no pod, no `ConfigMap`, no Secret's data. It is bounded by 2,000
objects per collection, 50 namespaces, 32 MiB per answer, and the scan's time budget (20 seconds
unless the request names another, at most 60). It reads five resource families; **each
collection is its own probe** with its own report, named `<family>.<collection>`
(`k8s.workloads.deployments`, `k8s.releases.secrets`, …):

| Family | Reads | Items | Facts |
|---|---|---|---|
| `k8s.workloads` | Deployments, StatefulSets, DaemonSets | `k8s.workload`, and a `database` for a workload whose image the role table knows as a database or cache | namespace, kind, images, container names, replicas asked for, labels (`app.kubernetes.io/*` and `helm.sh/chart` with values, the others by name), the Helm release it belongs to, the claims it mounts; state from readiness |
| `k8s.releases` | Secrets labelled `owner=helm`, metadata only | `k8s.release` | namespace, revision, status, chart (from its workloads' `helm.sh/chart` label) |
| `k8s.routes` | Ingresses, HTTPRoutes (when the cluster serves the Gateway API), Services (for links only) | `k8s.route` | namespace, API, class, hosts, paths with their Service and port, Gateways, TLS host names |
| `k8s.jobs` | CronJobs | `k8s.job` | namespace, schedule, suspended, time zone, images |
| `k8s.claims` | PersistentVolumeClaims | `k8s.claim` | namespace, storage class, size, access modes, bound volume, phase |

Items are linked: a route `routes_to` the workloads its Services select, a workload is `part_of`
its release and `mounts` its claims (a StatefulSet the claims of its templates), a database is
`owned_by` the workload that runs it. Readiness is the state (none asked for: stopped; all ready:
running; none ready: failed); while some replicas are not ready, the note `workload.degraded`
carries the counts. An object carrying Ever One's own `one.ever.co/` labels is marked managed and
cannot be adopted.

The access Ever One publishes for a cluster reads workloads only in the namespaces it works in.
A collection the credential may not list cluster-wide is read again in those namespaces (the
prepared ones, or the ones labelled `one.ever.co/managed`) as **another probe**,
`<family>.<collection>.namespaced`, whose note says in how many. So a grant that goes away never
makes things look gone (spec 080 decision 17: an item goes `gone` only after two scans in which
the probe that reported it ran `ok`):

- what was seen cluster-wide never ages from a read of a few namespaces;
- a namespace read that could not read every namespace reports `failed`, so nothing of that
  collection ages until each namespace is readable again;
- a collection the credential may list nowhere is `skipped` with the reason;
- a list cut short (more objects, or more namespaces, than are read) marks the scan's inventory
  as cut, and then nothing ages at all.

A namespace lookup or a list that fails (an error, an answer that is not a list, such as a
sign-in page behind a proxy) reports its probe `failed`, never "may not list". When the Services
behind the routes cannot be read this time, the routes are left as they were (their probes say
so) rather than shown without their links; when the credential may never read Services, the
routes are shown without links. An API server that cannot be reached at all makes the scan fail
as `offline`.

### Seeing beyond Ever One's namespaces

To let discovery see what runs in every namespace, bind a read-only role to Ever One's service
account. Discovery needs `list` on these collections (and `get` for the `status` of an adopted
item):

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: ever-one-discovery
rules:
  - apiGroups: ["apps"]
    resources: ["deployments", "statefulsets", "daemonsets"]
    verbs: ["get", "list"]
  - apiGroups: ["batch"]
    resources: ["cronjobs"]
    verbs: ["get", "list"]
  - apiGroups: ["networking.k8s.io"]
    resources: ["ingresses"]
    verbs: ["get", "list"]
  - apiGroups: ["gateway.networking.k8s.io"]   # only when the cluster serves the Gateway API
    resources: ["httproutes"]
    verbs: ["get", "list"]
  - apiGroups: [""]
    resources: ["services", "persistentvolumeclaims"]
    verbs: ["list"]
  - apiGroups: [""]
    resources: ["secrets"]                        # Helm's release records
    verbs: ["list"]
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: ever-one-discovery
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: ever-one-discovery
subjects:
  - kind: ServiceAccount
    name: ever-one
    namespace: ever-one-system
```

Leave out a rule to keep that collection to Ever One's namespaces (its probe then reads them one
by one, or reports `skipped`). The `secrets` rule is the one to weigh: Kubernetes cannot grant
"labels only", so it lets the credential read Secret values even though discovery asks the API
server for metadata only and keeps nothing else; without it, Helm releases are read in Ever One's
namespaces only.

Adopting a cluster item changes nothing in the cluster: no label, no annotation, no restart. The
plan offers `status` only for these kinds and says why ("control of cluster workloads comes with
the Kubernetes target"); a volume claim only describes storage and cannot be adopted on its own.

## The actions, the command line and MCP

Every action is one implementation behind `/v1/discovery/…`, `/v1/actions`, the assistant, MCP
and the CLI:

| Action | REST | CLI | MCP hint |
|---|---|---|---|
| `discovery.sources` | `GET /sources` | `ever-one discover` | read-only |
| `discovery.scan` | `POST /scans` | `ever-one discover <kind>/<id>` | — |
| `discovery.scans.list`, `.get` | `GET /scans[/{id}]` | `ever-one discover scans`, `discover scan <id>` | read-only |
| `discovery.items.list`, `.get` | `GET /items[/{id}]` | `ever-one discover items [--source …] [--kind …] [--gone]`, `discover item <id>` | read-only |
| `discovery.plan` | `POST /plans` | shown first by `ever-one adopt` | read-only |
| `discovery.adopt` | `POST /adoptions` | `ever-one adopt <item>… [--name …] [--project …] [--environment …] [--yes]` | — |
| `discovery.adoptions.list` | `GET /adoptions[?active=false][&resource=res_…]` | `ever-one adoptions [--released]` | read-only |
| `discovery.release` | `DELETE /adoptions/{id}` | `ever-one release <adoption> [--yes]` | destructive |
| `discovery.inspect` | `POST /adoptions/{id}/inspect` | `ever-one adopted status\|logs <adoption> [--lines N]` | read-only |
| `discovery.act` | `POST /adoptions/{id}/actions` | `ever-one adopted start\|stop\|restart\|reload <adoption> [--yes] [--request NAME]` | destructive |

The CLI talks to a running platform as the API key's account (`ONE_URL`, `ONE_API_KEY`) and
prints tables; `--json` prints the answer itself. `ever-one adopt` shows the plan (the name each
item gets, what changes where it runs, the verbs it will answer to and why not more) and asks
before it adopts; `--yes` skips the question, and without a terminal to ask on nothing is adopted
without `--yes`. `ever-one release` asks the same way, and so does `ever-one adopted` for a verb
that changes what runs. `ever-one adopted` sends a changing verb with an `Idempotency-Key`: the
name given with `--request`, else one it makes and prints (`request: cli-…`), so running it
again with the same `--request` after an `act_unconfirmed` answer is the same act, never a
second one. Exit codes: 0 done, 1 refused or not confirmed, 2 an error.

MCP lists the actions the principal may run as tools (`discovery__items__list`, …). A tool that
only reads (the reads, `discovery.plan` and `discovery.inspect`) carries `readOnlyHint`;
`discovery.release` and `discovery.act` carry `destructiveHint` and are never read-only, so a
client asks its person first. An action declares whether it only reads; by default, one checked
with a `…:read` permission that is not destructive.

## An adopted thing is a resource

Each adoption makes a resource of kind `adopted` in a project and an environment: the ones the
request names (`project`: a project's slug; `environment`: one of its environments), else the
project **Imported** (an app project, made the first time it is needed; two adoptions at once
still make one) and the environment `production`. Naming the default project (`Imported`, as the
console shows it, or `imported`, its slug, in any case) is the same as naming none. The
resource's spec is only the reference to what was found, `{ "source_kind", "source_id",
"item_key" }`; its name is made of the adoption's (`Shop Stack!` becomes `shop-stack`, then
`shop-stack-2`, `shop-stack-3` and so on when those are taken, with no fixed limit; when other
requests keep taking the free one at the same moment, a random suffix such as
`shop-stack-7k2m9q4x`). The adoption records it (`resource` in its answers) and
`GET /v1/discovery/adoptions?resource=res_…` finds the adoption of a resource. A project that is
not the team's, or an environment its project does not have, is 404, and nothing is adopted: the
environment, each resource's spec and labels are checked before "Imported" is made, so a refused
request leaves no project behind. A built-in environment (`production`, `preview`,
`development`) is made with its project; any other must exist.

It carries the system label `ever.runs-on` with its place's name as its source lists it (at most
63 characters, without control or bidirectional control characters), and its page's header says
where it runs ("Runs on Demo server, managed in place") where another resource shows its phase:
a kind managed elsewhere never waits for a target.

An `adopted` resource stands for something that runs outside Ever One's deploys:

- it is never placed on a target and never gets a release (`resources.plan` and a deploy refuse,
  with the reason `managed_elsewhere`);
- people do not create, change the spec of, protect (`prevent_destroy`), move, clone, import,
  delete or restore one through the resources API: each is refused with 409 and the reason
  `managed_elsewhere`. Adopt and release are the ways in and out. Its labels stay a person's to
  set, and the console's Settings tab offers only those (with a pointer to Discovered → Adopted);
  "New resource" does not offer the kind; a manifest cannot declare one either (`resources.import`
  refuses it with the same reason, in a plan too, even when it declares the resource exactly as
  it is);
- releasing the adoption removes the resource (it becomes a tombstone, purged after the grace
  period like any other) and keeps the adoption's history; nothing at the place changes.

Only the plugin that registered the kind acts on its resources (`KindRegistration::owner`;
`discovery` for `adopted`), and only for a member of the team: the resource model refuses another
plugin (`not-the-owner`), a principal who is not a member (`not-a-member`), and a removal that
names another kind than the resource's (`kind-mismatch`). The project registry makes "Imported"
only for a member, too. The host gives each plugin its own copy of the resources slot, bound to
it: a request through it that names another plugin is refused before the resource model sees it
(`not-the-caller`). Every copy shares the one resource model, so only the host's copy and the
`resources` plugin's may install it; any other plugin's copy is refused (`not-the-provider`).
A copy is bound once: only the host's copy binds, so a plugin cannot rebind its copy as another
plugin's or as the provider's (`not-the-root`). The releases, resource catalog, resource reader,
placement and project directory slots follow the same rule, with `resources`, `compute` and
`projects` as their providers.

One adoption of a place runs at a time: a request for a place whose adoption (or the recording of
whose scan) is under way is refused at once with 409 and the reason `adoption_under_way`
(retryable), rather than waiting for it. A scan does not wait for an adoption of its place either:
one asked for while the place is being adopted is refused the same way (one asked for while
another scan of the place runs or is being started is refused with `scan_running`; an adoption
marks the places it holds, so the refusal names the right one), and the scheduled scans
skip such a place (it stays due, and the next run takes it) and go on to the next one, so one
adoption never holds back the scheduled scans of every team. A scan already under way when an
adoption of its place begins waits for the place at most `scan_lock_wait_seconds` (the plugin
setting: default 10, 1 to 60) once its answer comes; past that it is closed as failed with
`adoption_under_way`, and nothing of its answer is stored.

How many adoptions run at once is bounded too, since each holds a pooled database connection for
as long as it runs, and two more while it makes a resource (the creation's transaction, and the
project lookup the creation makes inside it): a team has at most `adoptions_per_workspace` under
way (default 2, 1 to 10), and one server at most `adoptions_at_once` for all teams together
(default 4, 1 to 16, and never more than a third of the database pool, at least one). One more is
refused at once with 409 and the reason `too_many_adoptions` (retryable), before it asks anything
of the database. With the default pool of 20, four adoptions hold at most twelve connections and
leave eight to everything else; seven would want 21, so at most six run.

A setting above 4 shrinks that headroom: at 16 on the default pool the third of the pool still
lets six run, and six adoptions hold 18 connections and leave two to everything else, so raise
`ONE_DB_MAX_CONNECTIONS` with it. For the same reason the server refuses to start with a pool
below three (`ONE_DB_MAX_CONNECTIONS` at least 3, and the error says why): one adoption is always
allowed to run, and on a pool of two every resource it makes would wait for its project lookup
until the pool's 10-second timeout. On a pool of three to five, one adoption and a pass of the
platform's event consumers (two connections) can still wait on each other for that long. The
program engine's LISTEN and the compute relay's take none of the pool: each listens on a
connection of its own beside it. A serving process's live fan-out does hold one of its pool's
connections for good. With
`ONE_DB_ROLES=isolated` the three come from three pools (discovery's own, the resource model's and
the projects plugin's), so each needs only its share. A `ONE_DB_DOMAINS` that puts two or three of
those plugins in one domain needs that domain's pool (`ONE_DB_PLUGIN_MAX_CONNECTIONS`, default 2)
at that many connections. This holds without discovery too: making any resource asks for its
project inside its transaction, so the resource model and the projects plugin in one domain need
two. The server refuses to start with a smaller domain pool, and the error names the domain.
Giving those plugins domains of their own is usually cheaper than raising
`ONE_DB_PLUGIN_MAX_CONNECTIONS`, which raises every domain's pool.

An adoption makes its resources before it records itself, and runs to its end in a task of its
own, so a caller who goes away mid-request (a dropped connection) does not cut it short. It makes
them holding only its place's lock, each in a short transaction of its own, then records every
adoption of the request at once in one short last step that looks at the items again: a release
meanwhile that changes what a stack brings along refuses it with `plan_changed`. A project deleted
meanwhile refuses it with 409 `project_gone` (a project can be deleted whatever it holds; a custom
environment that holds resources cannot be, and is looked at again all the same): planning again
would not help, so the console says what happened and asks where the resources should go instead
of offering a new plan. The last step asks these questions before it locks the items, so its
transaction has no id while it waits for them. So no long transaction of an adoption holds back
the platform's event consumers. An adoption that has run for
`adopt_deadline_seconds` (the plugin setting: default 600, 1 to 900) gives up at its next step.
Whether the person may make the resources is asked once per adoption, not once per item, and
once more in the last step: someone removed from the team (or whose role lost `discovery:adopt`)
while the resources were made records nothing (403, `not-a-member` for a former member).
Whenever an adoption is refused or gives up after making resources, it removes them again, as the
platform (the resource model lets the platform remove such a resource, never make one), so they
go even when the person is no longer a member.

What a stopped process cuts short (resources made, adoption never recorded) the hourly job
`discovery.orphans` removes: every `adopted` resource older than an hour that no adoption in force
names, through the resource model as the platform (a tombstone, an event and an audit row). The
hour is four times the longest deadline, so the sweep never takes the resource of an adoption
still being recorded. Running the job again finds nothing more; `{"workspace": "<id>"}` sweeps one
team only. One run removes at most 200 resources in a team and 1,000 in all, and says so in the
log when it stops at a cap; the next run goes on (a table of adoptions restored from an older
backup would make every adopted resource look orphaned, and such a tombstone cannot be restored
by hand). `{"max_removals": n}` lowers both caps for one run. A payload whose `workspace` is not a
team id, or whose `max_removals` is not a positive integer, is refused (the job is parked), never
run over every team; the same holds for `discovery.scan_due`.

The resource's id is the name the place knows the adopted object by: it is the `resource` of each
entry of the place's alias map, and of each command. An adoption made before adopted things were
resources (or in a build without the `resources` plugin) has no resource, and its id (`adp_…`)
stays its name there: a place takes either, since each map it is handed replaces the last whole.

Without the `discovery` plugin (its cargo feature off), no plugin registers the kind `adopted`.
Existing `adopted` resources stay rows of their projects: listed and readable, never changed
(their kind is unknown), never deployed, and a person can delete them like any resource to clean
up; nothing acts on what they stand for. Built again with the plugin, they are their adoptions'
resources as before.

## Operating an adopted thing in place

Adopting changes nothing on the machine. After it, an adopted container, stack or service can be
asked for its status or log, or to start, stop, restart or reload where it is:

```http
POST /v1/discovery/adoptions/{adoption}/actions
Idempotency-Key: restart-2026-11-13-1
{ "verb": "restart" }

POST /v1/discovery/adoptions/{adoption}/inspect
{ "verb": "logs", "args": { "lines": 200 } }
```

The answer is the machine's own: `{ "state": "running" }` after an act, the state with since when
for `status`, the lines for `logs`. Reading is the action `discovery.inspect` (`status`,
`logs`; `POST …/actions` with a reading verb runs it too); changing is `discovery.act` (`start`,
`stop`, `restart`, `reload`), for `/v1/actions` and MCP alike. MCP advertises only
`discovery__inspect` as read-only.

- `discovery.inspect` needs `discovery:read`; `discovery.act` needs `discovery:operate` (admins
  and owners by default) and is refused with 403 otherwise.
- The adoption must be active and the workspace's own: anything else is 404, whatever the verb.
- The verb must be one the adoption recorded when it was made (what the place's source can carry
  out for the item's kind; a server does `status`, `logs`, `start`, `stop`, `restart` for
  containers and stacks, and `reload` too for services): another verb is 422 `verb_unavailable`.
- At a server, the verb must also be one its agent says it carries out now (see "What a server
  offers"): another is refused **before it is sent**, 501 `source_unsupported`, with what would
  allow it.
- A server whose agent is not linked answers 503 `source_offline`, which may pass when asked
  again; an object that went (or was renamed) since the last scan is 409 with "scan again".
- A change that was sent and not confirmed in time answers 504 `act_unconfirmed`, which is **not**
  retryable: it may have run, so look at the status first. Naming an act (the `Idempotency-Key`
  header, or `request` in the action's input) makes a retry the same act: the server answers it
  from its record instead of running it again.
- A server whose owner has not allowed it (below) is refused with what to set:
  `ONE_AGENT_ADOPTED=read or control` for `status` and `logs`, `ONE_AGENT_ADOPTED=control` for a
  verb that changes what runs, then a restart of the agent. A verb the agent cannot carry out
  there although its owner allows it (a service, for an agent in a container) says so, and an
  agent too old to say what it carries out is told to be updated.
- An adoption the server will not act on (something it never acts on, such as remote access,
  adopted before the plan refused it) answers 422 `aliases_refused` with the server's reason. The
  server drops that one entry from its alias map and keeps the rest in force, so every other
  adoption there still answers. The adoption shows the reason as `place_refused` (with
  `place_refused_at`) on every surface until the server takes it again, and the console shows the
  reason instead of its buttons. An adoption whose item went from the server is left out of the
  map.
- Something the plan would refuse because it may never be adopted (Ever One manages it, a part of
  the system, a part of the host itself) carries that on the item itself (`refusal: { reason,
  detail }`), so the console offers no box to tick for it and says why in the plan's words.
- Each act leaves two audit rows: `asked`, written before the server is asked, and `answered`
  with the outcome; with who asked and through which surface (console, API key, assistant),
  never what the machine answered (a log's lines are the person's, not the audit's). The act
  finishes and is recorded even when the caller goes away. A verb that changes what runs also
  publishes `discovery.acted` on the workspace's discovery topic.

Before every act, and after each adoption or release (best effort, in the background), the
platform hands the place its whole alias map: one entry per active adoption there whose item is
present, the one acted on first. Map hand-overs and acts at one place take turns, so an older map
never lands after a newer one. An entry's name is the adoption's resource id (see "An adopted
thing is a resource"); the adoption's id (`adp_…`) stands for the plan the person confirmed,
which the agent asks for before it changes anything.

The place answers each map with the entries it dropped, each with why, and (a server) what it
carries out in place now. The platform keeps both: each dropped adoption's reason, and the
server's offer. When the answer changes which adoptions the place refuses, or what it offers, it
publishes `discovery.place_answered` (`id` and `source_id`, the place's id, `source_kind`,
`allows`, and the adoptions newly `refused` and `cleared`, never the reasons) with an audit row of
the platform's own.

### What a server offers

Every scan of a server, and every answer to its alias map, says what its agent carries out in
place now: what its owner allows (`off`, `read` or `control`) and, per kind, the verbs its
providers can do of those. Ever One offers nothing else:

- **The plan** lists only those verbs under the verbs an item will answer to. Each other verb of
  its kind is under `missing` with `why: "not_offered"` and a `detail` in the server's words: what
  to set in `ONE_AGENT_ADOPTED`, that its agent cannot do it there, or that its agent is too old to
  say (update it, then scan again).
- **An adoption** records every verb its plan could offer, offered or not, so a server whose owner
  allows more later answers to it without adopting again. Its `verbs` are what it answers to
  now; `not_offered` lists the others, each with why. The console's buttons, the command line's
  `adoptions` table and the assistant read these.
- **An act** of a verb the server does not offer now is refused before it is sent (above).

A server that never said (its agent is older than this, or it was not scanned since) offers
nothing until it says.

### Off unless the server's owner turns it on

The agent does none of this unless the server's owner sets `ONE_AGENT_ADOPTED` in the agent's
environment. It is read once at start, and the agent's start-up log says which mode it runs in.

| `ONE_AGENT_ADOPTED` | What Ever One may do with what was adopted on this server |
|---|---|
| `off` (the default, and any other value) | nothing: the agent does not offer the commands, and Ever One is told they are not supported |
| `read` | keep the list of adopted objects, read their status and their logs |
| `control` | also **start, stop, restart and reload them**: Ever One can then start and stop what was adopted on this server |

### Only what this server's Ever One signed

Every command carries the id of the plan the person confirmed, and Ever One signs the command,
plan id and payload, with the key the agent pinned when it enrolled for its certificate. The agent
checks that signature before any of its handlers runs, and refuses a command that fails it.

- **No certificate, nothing in place.** An agent that has no certificate from its Ever One yet has
  pinned no key, so it cannot tell that a request comes from its Ever One. It takes no alias map,
  offers nothing and refuses every verb. Ever One shows, next to every verb the owner allows, that
  the server's agent has no certificate yet. The agent asks for one each time it links.
- **A map holds only under the key it came with.** The agent keeps its alias map with the key, and
  the node, its command was verified under. When the agent enrolls again or Ever One's key
  changes, nothing in the kept map holds until Ever One sends the map again, which it does before
  each act. A map an older agent kept holds nothing either.

### Only what this server found, and never the system

The agent acts **only on objects named in its alias map**: the list of the platform's resource
ids, each with its kind and the object's own name on the machine (a container's name, a Compose
project's name, a unit such as `shop.service`). A command about anything else is refused before
anything runs.

A new map is checked against the agent's own scan. Every entry must be something this server
found, of a kind that can be adopted, and pass the one predicate the platform's plan applies too
(`ever_one_discovery_api::admission`): not created by Ever One, not a part of the system, and not
a part of the host itself. That last is refused whatever the scan says: remote access (`ssh`,
`sshd`), consoles and rescue shells (`getty`, `debug-shell`, `emergency`, `rescue`), the service
manager and its bus (`systemd-*`, `dbus*`), firewalls and networking (`nftables`, `firewalld`,
`ufw`, `iptables*`, `network*`, `NetworkManager`), the container engines (`docker`,
`containerd`, `podman`), `cron`, `sudo`, `polkit`, `auditd` and Ever One's own agent (`ever-*`).
So is the container the agent itself runs in. A refused entry is **dropped**: the rest of the map
replaces the previous one, and the answer names each dropped entry and why. A map whose shape is
not valid is refused whole, and the previous map stays. Ever One keeps that reason on the
adoption until the server answers a map again; the adoption's page shows it with one action,
**Check again**, which asks the adopted thing's status: the server is handed its map first, so the
reason goes when the server finds the thing now, and stays when it does not. No verb that changes
what runs is offered on a refused adoption.

The scan a map is checked against is kept for 15 minutes when every probe the map needs finished
(`ok`, or `skipped` because what it reads is not at this place: a server without a container
engine does not scan again for every map naming a container). A probe that failed or ran out of
time in it, including a container engine that is there but did not answer, counts only for what
that probe finds: a map naming only services is checked against it when the container engine's
probe hung, and one naming a container is checked against a new scan, made at most once per 30
seconds (a scan with that probe failing again is reused for up to 30 seconds). So when an engine
stops answering for a moment, the containers and stacks adopted there are found again by the
first map handed over once it answers and the scan that missed them is 30 seconds old. A probe
that keeps not finishing is waited for less and less often: from the third scan in a row in which
it did not finish, each such scan is reused twice as long as the one before (60 seconds, then 2,
4 and 8 minutes, then 15 minutes at most), so a map naming a container on a server whose engine
hangs does not wait for that engine every 30 seconds. The first scan in which the probe finishes
starts over at 30 seconds. That has a cost when the engine answers again. After seven such scans
in a row, a map naming a container there is checked against the last scan until it is 15 minutes
old, so the agent can drop the container from the map as not found for up to 15 minutes. Its
reason names the probe that did not finish and how soon a new scan looks for the container: the
wait that scan's streak makes (30 seconds for the first two in a row, then 60 seconds, 2 minutes
and so on) after that scan at the soonest, each scan after it waiting longer while the probe keeps
not finishing, up to 15 minutes.
An entry the scan did not find (an object made since) makes the agent scan once more before it
drops it, at most once per 30 seconds (enough for a person adopting what they just started, and a
bound on how often a map makes the server scan), unless that scan already looked for it: it was
made for a map naming that entry, and the probe for its kind finished. Such a miss is remembered
for 3 minutes, not for the life of the scan: an adoption the server never finds does not make it
scan on every act, and a container removed and made again under its name while a scan ran is found
by the first map after those 3 minutes.

The platform's inventory treats a scan with the engine probe `failed` as partial: the containers,
stacks and routes the engine found before stay as they were (not marked gone), and the scan says
some probes did not finish.

Control is offered only with a usable state directory (`ONE_AGENT_STATE`, owned by the agent's
user and writable by nobody else): without one, every change would be refused, so the server
offers reading only and says why (`unlogged`). Ever One then says, next to each change it does not
offer and when one is asked for, that the agent has no usable state directory, and how to set
`ONE_AGENT_STATE`.

| Command | Mode | Does |
|---|---|---|
| `adopted.aliases` | `read`, `control` | replaces the alias map (at most 2,000 entries) with its entries this server takes; answers `{ aliases, refused: [{ resource, why }], allows, verbs }`, and `unlogged: true` in `control` without a usable state directory |
| `adopted.status` | `read`, `control` | the state (`running`, `stopped`, `failed`, `unknown`), since when, one line of detail |
| `adopted.logs` | `read`, `control` | the newest lines (200 unless asked for 1 to 2,000), user and password of URLs removed |
| `adopted.start`, `adopted.stop`, `adopted.restart`, `adopted.reload` | `control` | the act, then the state read back |

- **Containers and stacks** go through the engine's API socket. A container is looked up by its
  exact name and then addressed only by its full id, so a name that no longer exists can never
  reach another container whose id happens to start with it. A stack's members are the
  containers carrying its Compose project label, without one-off runs (`compose run`), acted on
  one by one (stopped in reverse order of their names); when the command's time runs short, the
  members not yet reached are reported as not attempted. Nothing is created, removed or
  reconfigured, and nothing runs inside a container.
- **Services** are read from their control group, as the scan reads them. Only an agent running
  on the server itself (host root `/`, the service manager running, not inside a container)
  controls them, with `systemctl <verb> <unit>` or reads `journalctl -u <unit>`, both found only
  in `/usr/bin` or `/bin`, run with an empty environment and a time limit (120 seconds for start,
  stop and restart). An agent in a container answers `status` only.

### The server keeps its own record

The agent keeps its state in its state directory: `ONE_AGENT_STATE`, or `/var/lib/ever-one`
(created readable by its owner only) when it runs on the server as root. The directory must
belong to the agent's user and be writable by nobody else, or it is not used. There:

- `aliases.json` holds the alias map, loaded at start;
- `actions.log` gets a line for every replacement of the map (with how many entries it dropped)
  and for every start, stop, restart and reload: one before, one after with its duration and outcome (also when the command ran out
  of time half-way), or one when it was refused. Each line says who asked and under which plan,
  never a payload. The file is rotated at 10 MiB, keeping one older file.

**No change without its line:** in `control` mode a start, stop, restart or reload is done only
after its line was written. Without a usable state directory every change is refused, and the
start-up log says so.

## In the console

**Infrastructure → Discovered** (`/discovery`; one place at `/discovery/<source kind>/<place id>`)
is the page "Found on <place>". It needs `discovery:read`.

- **Places.** Every place a source lists, by source kind, with whether it is online and its last
  scan ("scanned 3 minutes ago, 42 items, 2 new"). Without any place, the page says to connect a
  server first and links to Servers.
- **Scan now** scans the open place (`discovery:scan`). A refusal is said in words: scanned a
  moment ago (wait a few seconds), the agent is offline, the agent is too old to scan. The page
  follows the workspace's live topic; while the stream is down it says what it shows is "as of"
  the last update.
- **Every scan stays partial.** When the place's last scan says its agent may not open the
  container engine's socket, the page says so once, with what to do: give the agent's user access
  to that socket (for example, add it to the group that owns the socket), restart the agent, then
  scan again. Until then no container is read there, and none found before is taken as gone.
- **Found** lists what the scan found, in groups: Apps (things whose role is an app, and stacks),
  Databases and caches (database items; a database or cache container that no database item
  stands for is listed there itself), Sites, Schedules, Open ports, Everything else (proxies,
  system services, the containers database items stand for, volumes, networks, certificates).
  What Ever One made itself is listed apart under "Already managed by Ever One" and cannot be
  adopted. Gone items show only with **Show gone**. Each group folds and shows its count.
- **A row** shows the state, the name and what it is (its role's product and version, or its
  class), the kind's two summary facts (published ports as `8080→80`), the notes as badges in
  words, "Adopted as …" or "Adopted with …" (it came with its stack), and "guess" when the owner of
  an open port was inferred.
- **The item panel** (a click on a row) lists every fact: variables by name only, with a mark on
  names that look like secrets (the scan never reads a value); the things it is connected to,
  each a link to that thing's panel (site → container → database); its notes explained; its
  history (found, changed with the facts that changed, gone, back) and its adoptions.
- **Adopt.** Tick what is yours and press Adopt (`discovery:adopt`). The plan opens in a sheet
  whose first line is "Nothing on the server changes": per item the name it gets (editable), what
  it will answer to ("Status only" when it is kept running by something Ever One can watch but not
  drive, with the reason for each verb it will not answer to; at a server, only what its agent
  offers now, with what would allow the rest), what comes with it (a stack's containers) and the
  notes to read first; and what cannot be adopted, with the reason (a part of the host itself, a
  part of the system, what Ever One manages). **Where
  they go**: a project of the team and one of its environments, shown as the default "Imported
  (the default, made if missing)" and `production`; the environments listed are the chosen
  project's own. When the team's projects cannot be read (a role without `projects:read`), the
  sheet says they go to Imported. Adopt sends the plan's digest: when the place changed since, the
  sheet asks to review the new plan.
- **Map** draws what talks to what at the place in three columns: sites, then the services and
  containers they send traffic to (a stack holds its apps: "With shop-app-1"), then the databases
  and caches those run with. It is drawn only from the links the scan found (`routes_to`,
  `served_by`, `owned_by`, `part_of`): a port leads to what holds it, a container a database item
  stands for is drawn as that database. Pointing at a card (or focusing it) lights its path and
  dims the rest; a click opens its panel. Each card says its connections in words ("From
  shop.example.com (via shop-app-1)", "To shop-db-1"), so a phone, where the columns stack and no
  lines are drawn, shows the same map. A column draws at most 200 things and counts the rest.
- **History** lists the place's scans, newest first (the last 30 are kept): when each ran, how it
  ended (done, partly done, failed with why), what it found, changed or lost ("the first look, 17
  items", "42 items, 2 new, 1 gone"), and who asked (a person, the schedule, the agent's first
  link, or a change the agent saw).
- **Adopted** lists the workspace's adoptions (name, what, the resource it became as
  `project / environment`, linking to its page, where, by whom, when) from
  `GET /v1/discovery/adoptions`. **Release** asks for the adoption's name to be typed: nothing on
  the server changes, Ever One stops managing it, its resource goes, and its history stays.

Without `discovery:scan` or `discovery:adopt` the page is read only: the buttons and boxes stay,
disabled, with the permission they need. With the `discovery` plugin left out of the app's
`one.plugins.json`, the console ships none of it; the page is its own chunk, loaded on the first
visit.

### An adopted thing's page

The resource page of every `adopted` resource opens on the tab **In place** (the discovery
plugin's; it needs `discovery:read`, and the resource's other tabs stay):

- **Adopted in place**: its state as last found, what it is, where it runs (a link to its place
  under Discovered), its key there, when it was last seen, and since when it is gone if it went.
- **Where it runs**: the verbs it answers to at its place now, as buttons; the ones its place does
  not offer now are listed with the place's words for what would allow them, and an adoption its
  place will not act on says why above them. **Status** and **Logs** read
  (the last 200 lines, shown as text); **Start**, **Stop**, **Restart** and **Reload** change
  what runs, so each asks first ("Restart shop?") and is sent with a name of its own (an
  `Idempotency-Key`). They need `discovery:operate`: without it they are disabled with that
  reason. When the server's owner has not allowed changes (or reading), its answer's own sentence
  (what to set in `ONE_AGENT_ADOPTED`) is shown and the buttons it refuses are disabled with it. A
  change sent and not confirmed in time says it may have run: check its status before trying
  again. Verbs a place records that the page does not offer yet (running a command, backing up)
  are named.
- **Read first**, **Connected to**, **Facts** and **History**: the item's notes, its links to the
  other things of its place, every fact (variables by name only), when it was adopted and what
  scans saw since.

A released adoption's resource is gone from its project; a stale link to it says it is not
adopted any more.

## Adding a probe

A probe family is a crate that implements `Probe` (and `Refiner` when it connects things) from
`crates/contracts/discovery` and returns a `ProbeSet`. `crates/discovery-scan` composes the
standard families, one cargo feature each (`engine`, `host`, `web`, `roles`); a binary that wants
another family merges its set in, and a build without a feature ships none of that family.
