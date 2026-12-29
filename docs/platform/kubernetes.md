# Kubernetes

How Ever One attaches Kubernetes clusters, talks to them and writes Kubernetes objects. This page
describes what the build contains today; spec 028's internal TLS, cluster agent, Helm charts
and metering are not in it.

## Attaching a cluster

A workspace on a plan that includes bringing your own Kubernetes (Enterprise) attaches a cluster with
a kubeconfig. The cluster becomes a `kubernetes` target of the workspace (see
[compute](compute.md#targets)), with its health, capabilities and capacity kept current.

```bash
ever-one kubernetes rbac --scope cluster > ever-one-rbac.yaml   # apply it in the cluster first
ever-one kubernetes attach --name lab --kubeconfig ./lab.kubeconfig
ever-one kubernetes list
ever-one kubernetes validate tgt_…
```

1. **Give Ever One its access.** `kubernetes.rbac` (`GET /v1/kubernetes/clusters/{id}/rbac`,
   `ever-one kubernetes rbac`) prints the YAML to apply: the `ever-one-system` namespace, the
   `ever-one` service account, and two roles. `ever-one-cluster` (cluster-wide) reads nodes and
   classes, manages namespaces, and may bind only the second role. `ever-one-workloads` (bound per
   namespace) holds what workloads are made of. With `--scope namespaces` Ever One gets only the
   workloads role, bound by you in each namespace you prepared, and holds no cluster-wide right.
   The YAML and the validation below come from one table, so they always agree.

   The YAML also holds what [builds](builds.md#builds-on-kubernetes-clusters) need on a cluster
   marked for them:
   - the namespace `ever-builds`, with the workloads role bound there;
   - the right to create pods.

   Validation never asks for these, so a cluster that takes no builds need not have them.
2. **Attach** (`kubernetes.attach`, `POST /v1/kubernetes/clusters`). Mode `token`: a kubeconfig
   with one static credential (a service-account token, or a client certificate and its key) and
   the cluster's CA embedded. Refused, each with its reason (`reason: refused-kubeconfig`): a user
   that runs a command (`exec`) or an `auth-provider` plugin, a field that points at a file, a
   `proxy-url`, `insecure-skip-tls-verify`, a server that is not `https://`, a `tls-server-name`
   that is not a DNS name (an address, or one with a port, a path, `?`, `#` or `@`:
   the request is made to that name, pinned to the address), a user name and
   password, YAML anchors or aliases, a key written twice in one mapping, a file larger than
   256 KiB, nested deeper than 128 levels, holding more than 50,000 nodes or more than 4 MiB of
   text once its tags are spelled out (`%TAG`), several contexts without one chosen (`--context`).
3. **The address is pinned.** The API server's name is resolved once, at attach; every later call
   goes to that address. An address that is private, loopback or shared
   (`reason: network-refused`) is refused unless the installation sets `allow_private_api_servers`
   (a self-hosted installation next to its clusters). A link-local or cloud metadata address
   (`169.254.0.0/16`, `fe80::/10`, `fd00:ec2::/64`, `fd20:ce::254`, `100.100.100.200`,
   `168.63.129.16`) is refused even then.
4. **The attach program** (`kubernetes.attach`, a durable program) connects, validates, discovers
   and activates the cluster. When validation finds something missing, the program waits for a
   person: apply the RBAC, then `kubernetes.validate` (or replace the credential with
   `kubernetes.update`), and it goes on.

The credential is stored sealed and never returned, logged, put in an event or in a program's state.
`kubernetes.update` replaces it with a new kubeconfig for the **same** API server
(`reason: server-changed` otherwise) and checks it at once; it also changes the cluster's settings
(`route_api`, `gateway_ref`, `ingress_class`, `ingress_namespaces`, `cluster_issuer`, `tls_mode`,
`egress_allow`, `node_selector`, `tolerations`, quota and limit range, `builds_enabled`).

Modes `agent` (the cluster dials out to Ever One) and `in-cluster` are refused in this build
(`reason: unsupported-mode`).

### GitOps targets

A GitOps target is a repository a GitOps controller (Argo CD, Flux, or none) applies:
`kubernetes.gitops_attach` (`POST /v1/kubernetes/gitops`) names one of the workspace's repository
connections, its host, the repository (`owner/name`), the branch (`main`), a path under the
repository, the layout (`flat` or `fleet-v1`), the controller, and optionally an attached cluster
that shows what the controller applied (the observer). Ever One checks the connection reads the
repository and the branch exists, then adds a `gitops` target to the workspace. Ever One writes to
the repository only through that connection; the credential stays with the connection.

On attachment, `healthy` in the compute directory means the repository connection read the
configured branch. To recheck an existing workspace target without changing its settings,
run `ever-one kubernetes gitops update tgt_…` and inspect `health` and `health_at` with
`ever-one targets get tgt_… --json`. A missing branch reports `degraded`. Check the
deployment separately to learn whether the App is running.

For your own Kubernetes fleet, use the `flat` layout and attach the cluster as an observer
if you need confirmed readiness. Keep `auto_merge` off to review the change request before
the controller can apply it. The observer needs read access to the namespace in that request.

Start with an internal Service. For a public route on a shared cluster, set the intended
hostnames explicitly. An Ingress rule with no host can match any hostname. The default
`flat` network policy allows incoming traffic from the same namespace. If your ingress
controller runs in another namespace, review and add a separate policy allowing traffic
from that controller to the intended pods and port. An observed rollout confirms the
deployment and route objects. Test the public hostname separately.

The repository can be on GitHub or GitLab:

- **GitHub:** a GitHub App installation writes with a token minted for that one repository with
  `contents: write` and `pull_requests: write`; a personal access token writes as itself. Change
  requests are pull requests.
- **GitLab:** the connection's token needs at least Developer on the project. A protected target
  branch also decides who may merge. Change requests are merge requests.
- A connection without a credential proposes nothing.

Each proposal is one commit on top of the branch as Ever One last read it. A branch that has moved
since is refused, never forced.
A release placed on a GitOps target becomes one change request: the resource's objects as files
under `<path>/<namespace>/` (one file per object, and the namespace's `kustomization.yaml`, which
Ever One marks and keeps), committed once on a branch `ever-one/<environment>/<resource>-…` and
proposed into the target's branch. A release that changes no file opens nothing; while one is
open, the next waits. Files someone else adds to the folder are never touched. Once the change
request is merged, a target with an observer shows what the cluster runs; without one it shows
the release as delivered, never as running. With `auto_merge` on, Ever One merges each change
request right after opening it, as far as the host's rules allow (a request the host will not
merge yet stays open for a person). `kubernetes.gitops_update` changes the controller,
`auto_merge` and the observer; the repository, branch, path and layout stay, since the files
already proposed live there (attach another target to use others).

A rollout (`deployments.rollout`) onto a GitOps target waits for the merge as long as it takes,
looking once a minute; its readiness timeout starts only once the change request is merged. With
an observer it then waits for the cluster to run the release, as on an attached cluster. Without
one it ends **delivered**: the release becomes the resource's current one and the deployment says
`unknown` with "delivered (merged …)", never `ready`. Canceling the rollout (or its failing)
before the merge closes the change request with the reason and changes nothing in the repository;
the next release's change request says "Supersedes #N". Promote into an environment placed
on a GitOps target is refused: a release reaches the next environment by the branch cascade.

New `flat` workload rollouts record the platform release ID on the Deployment and route objects
with the `one.ever.co/release` label. The observer waits for that ID, the proposed image
in the Deployment and current ReplicaSet, an observed generation and ready replicas.
An older rollout still serving traffic cannot confirm the new one. The label stays off the
pod template so a new release alone does not restart healthy pods. Closing a new proposal
without merging it fails that rollout and leaves the previous release in place.

**The fleet layout and the fleet target.** A target with the `fleet-v1` layout proposes the render
of the registered app the resource is (spec 021: the resource's name is the app id, its
environment maps to `dev`, `stage` or `prod`), the same files `ever-one apps render` writes, and
only the files that differ from the branch. It never proposes a removal, and it refuses a folder
its render did not write. In `prod` it keeps the image digests the app's folder has, whatever the
release runs, and refuses a release when an image there has none: production moves by a commit that
changes a digest (see [Or do it locally](#or-do-it-locally)). Staff with the `compute` scope attach a platform target
(`scope: platform`, `--platform`): compute's offers make it available to workspaces, and its
connection stays the one of the staff member's workspace. A platform `fleet-v1` target takes
placements only from staff with `admin:apps`, whatever its offers say. No `fleet-v1` target merges
its own change requests: `auto_merge` is refused at attach and at update, since the merge is the
fleet's live change. Staff list the platform's targets with `scope: platform` (`--platform`).
The registered app uses the fleet's own namespace. A merge reports delivery with an
`unknown` runtime state, even when a workspace observer is configured.

```bash
ever-one kubernetes gitops attach --name apps --connection github --host github.com   --repository acme/deploy --path clusters/prod --controller argocd --observer tgt_…
ever-one kubernetes gitops list
ever-one kubernetes gitops get tgt_…
ever-one kubernetes gitops update tgt_… --auto-merge false
ever-one kubernetes gitops attach --platform --name fleet --connection github --host github.com   --repository acme/k8s-gitops --layout fleet-v1 --controller argocd   # staff
ever-one kubernetes gitops list --platform   # staff
ever-one kubernetes gitops remove tgt_…   # the repository is left as it is
```

### Detaching a cluster

`kubernetes.detach` lets go of a cluster. By default (`leave`) Ever One forgets it and every
workload it placed there keeps running, untouched. With `--remove` every resource Ever One runs
there is destroyed first; it asks for the answer to the export offer (`--export exported` once each
resource is exported, or `--export declined`) and refuses without it. Either way the cluster leaves
the target registry and every list, and its name is free to attach again.

### Validation

`kubernetes.validate` (`POST /v1/kubernetes/clusters/{id}/validate`) checks:

- the version: Kubernetes 1.34 or newer (the plugin settings `oldest_minor` and `newest_minor`; a
  version newer than the newest tested is accepted with a warning);
- every permission of the published RBAC, read with a `SelfSubjectRulesReview` in each namespace
  Ever One works in and asked again with a `SelfSubjectAccessReview` when the rules do not show it.
  Each missing one is listed (`create pods/exec`, `patch networkpolicies.networking.k8s.io`) with
  the role that grants it. A rule of an add-on (cert-manager, CloudNativePG, Gateway API, …) is
  asked for only when the cluster serves its API group. A credential that may do everything passes
  and is reported as `broader_than_needed`.

### Discovery

Every 10 minutes (job `kubernetes.discover`) and at attach, Ever One reads the version, the API
groups, the nodes (ready, architecture, allocatable CPU and memory, zone and region, control-plane
taints), the storage, ingress, gateway, runtime and snapshot classes, and the cluster issuers. It
never lists a cluster's pods or secrets. The target registry gets:

| Capability key | From |
|---|---|
| `arch`, `regions` | the managed nodes (ready, no control-plane taint) |
| `kubernetes_version` | `/version` |
| `route_api` | the cluster's setting, else `gateway` when a gateway class exists and a Gateway is named, else `ingress` when an ingress class exists, else `none` |
| `protocols.http`, `public_ingress` | `route_api` is not `none` |
| `storage_classes`, `volume_expansion`, `volume_snapshots` | the storage and snapshot classes (`volumes` stays `none` until volumes are mounted on clusters) |
| `autoscaling` | the cluster serves `autoscaling` and `metrics.k8s.io` |
| `operators` | the API groups of cert-manager, CloudNativePG, External Secrets, the Prometheus operator, volume snapshots, the Gateway API |
| `load_balancer` | an installed load-balancer implementation, or nodes a cloud's controller manages |
| `dual_stack` | every managed node has an IPv4 and an IPv6 pod range |

Capacity is the managed nodes' count, CPU and memory. Three failed passes in a row make the target
`unreachable`; the next good pass makes it `healthy`. A change is one `kubernetes.cluster_changed`
event on the `kubernetes:<workspace>` topic (id, name, mode, health, version, ready nodes).

The verbs are claimed by the adapter below: `logs` and `exec` always, `metrics` where the
cluster serves the metrics API.

What already runs in an attached cluster (its workloads, Helm releases, routes, scheduled jobs and
volume claims) is read by a separate, on-demand or scheduled scan: the cluster is a place of the
discovery source `kubernetes` (see `discovery.md`). That scan lists workloads and Helm's release
records (labels only), which this discovery pass never does.

### Surfaces and permissions

| Action | REST | CLI | Permission |
|---|---|---|---|
| `kubernetes.attach` | `POST /v1/kubernetes/clusters` | `ever-one kubernetes attach` | `kubernetes:manage` |
| `kubernetes.clusters` | `GET /v1/kubernetes/clusters` | `ever-one kubernetes list` | `kubernetes:read` |
| `kubernetes.cluster` | `GET /v1/kubernetes/clusters/{id}` | `ever-one kubernetes get` | `kubernetes:read` |
| `kubernetes.update` | `PATCH /v1/kubernetes/clusters/{id}` | `ever-one kubernetes update` | `kubernetes:manage` |
| `kubernetes.validate` | `POST /v1/kubernetes/clusters/{id}/validate` | `ever-one kubernetes validate` | `kubernetes:manage` |
| `kubernetes.rbac` | `GET /v1/kubernetes/clusters/{id}/rbac` | `ever-one kubernetes rbac` | `kubernetes:read` |
| `kubernetes.orphans` | `GET /v1/kubernetes/clusters/{id}/orphans` | `ever-one kubernetes orphans` | `kubernetes:read` |
| `kubernetes.render` | `GET /v1/kubernetes/resources/{id}/manifests` | `ever-one kubernetes render` | `kubernetes:read` |
| `kubernetes.detach` | `POST /v1/kubernetes/clusters/{id}/detach` | `ever-one kubernetes detach` | `kubernetes:manage` |
| `kubernetes.gitops_attach` | `POST /v1/kubernetes/gitops` | `ever-one kubernetes gitops attach` | `kubernetes:manage` |
| `kubernetes.gitops_targets` | `GET /v1/kubernetes/gitops` | `ever-one kubernetes gitops list` | `kubernetes:read` |
| `kubernetes.gitops_target` | `GET /v1/kubernetes/gitops/{id}` | `ever-one kubernetes gitops get` | `kubernetes:read` |
| `kubernetes.gitops_update` | `PATCH /v1/kubernetes/gitops/{id}` | `ever-one kubernetes gitops update` | `kubernetes:manage` |
| `kubernetes.gitops_remove` | `DELETE /v1/kubernetes/gitops/{id}` | `ever-one kubernetes gitops remove` | `kubernetes:manage` |

Every action is also an MCP tool and an assistant tool. Members read; admins and owners manage. Two
tests keep the surfaces together: every action has a route and an operation in the OpenAPI document
(each `{…}` of a path a path parameter), and every action has a CLI subcommand. The console page
for clusters is not built yet.

### Plugin settings (`ONE_PLUGIN_CONFIG`, key `kubernetes`)

| Setting | Default | What it does |
|---|---|---|
| `allow_private_api_servers` | `false` | Reach API servers at private, loopback or shared addresses (never link-local or cloud metadata ones). |
| `oldest_minor` | `34` | The oldest Kubernetes minor version accepted. |
| `newest_minor` | `37` | The newest tested; newer ones pass with a warning. |
| `timeout_seconds` | `20` | How long one call to an API server may take. |
| `acme` | none | `{ server, email, ca_pem? }`: the ACME directory route certificates come from on clusters that name no `ClusterIssuer` (below). |

## Running workloads on a cluster

An attached cluster is a `kubernetes` target with an adapter: a resource placed on it is rolled
out by the same program as on any target (`deployments.rollout`), with the same plan, apply,
observe, logs, exec, metrics, destroy and export. The adapter passes the compute conformance
suite on a real cluster (the kube-sandbox, below).

**Where things go.** Each project environment gets its own namespace, named from its ids
(`ever-<project>-<environment>`, cut to fit and made unique with a short hash), labelled for
Ever One and for Pod Security Admission `restricted`. It holds a default-deny `NetworkPolicy`
(traffic in from the same namespace and from the namespaces the cluster's route controller runs in:
`kubernetes.update --ingress-namespace <ns>`, by default the named Gateway's; out to the cluster's DNS, the same namespace and the
internet minus private, link-local, shared and loopback ranges, plus the cluster's `egress_allow`
ranges) and a `LimitRange` (100m and
128 MiB requested, 1 CPU and 1 GiB at most, for a process that names no size). With a
`precreated` scope the one prepared namespace is used as it is.

With the quota on (`quota_enabled` of `kubernetes.update`, on by default), the namespace also holds a
`ResourceQuota`, rewritten whenever a resource is applied or destroyed there:
- **CPU and memory limits:** every Ever One process in the namespace, times its replicas (or its
  autoscaler's maximum) plus the one pod a rolling update adds, plus a fifth. A process that names no
  size counts at the `LimitRange`'s 1 CPU and 1 GiB.
- **Pods:** counted the same way.
- **Claims and storage:** what is there now.
- **No `LoadBalancer` or `NodePort` Service.**

A resource being applied counts at the larger of its old and new size, so a rollout is never
refused by its own quota. With the `LimitRange` off, the quota keeps only the counts: a quota on
limits would refuse every container that names none. Switching the quota off removes it at the
next apply. Pods run on the nodes the
cluster's `node_selector` names and tolerate its `tolerations` (a cluster shared with other
workloads can keep Ever One's on its own nodes).

**What a process becomes.** A `Deployment` and, when it listens, a `Service`, both named
`<resource>-<process>`. Every pod runs as a non-root user (uid and gid 10001 unless the image
names a numeric user), with seccomp `RuntimeDefault`, no privilege escalation, every capability
dropped, a read-only root with an `emptyDir` at `/tmp`, no service-account token and no service
links. Images are pulled by digest. A rollout never takes a ready replica away before its
replacement is ready (`maxUnavailable: 0`), except a `singleton` process's: it never runs twice,
so its Deployment uses `Recreate` (the replica stops before the new one starts, and the plan
says so before the deploy) and it gets no disruption budget. Two or more replicas spread over
nodes. Values are inline environment variables, so a change rolls the pods.

Every object carries `app.kubernetes.io/managed-by=ever-one` and `one.ever.co/{workspace,
project,environment,resource,process}`. A Deployment's annotations hold the process's
definition hashes and image digest (`one.ever.co/spec-hash`, `…/template-hash`,
`…/image-digest`); the pod template holds only what does not change with the replica count, so
scaling restarts nothing and any other change rolls the pods.

**What it reports.** For each process: its definition, how many replicas of that definition
are ready, what still serves of the one it replaces during a rollout, restarts, the last exit,
and its state (`running`, `starting`, `not-ready` for a failing readiness probe, `degraded` for a
crash loop or an image that cannot be pulled).

**One key, one effect.** The keys of the applies and destroys a resource has seen are kept in its
journal, a `ConfigMap` `<resource>-keys` in its namespace that no destroy removes (with the
workload last applied, which export gives back): a repeated or late key changes nothing.

**Inventory and orphans.** The journal also lists every object the last apply wrote. The next apply
deletes what that list holds and the new definition no longer has (never a volume claim); a destroy
deletes the list. An object someone made or labelled by hand as a resource's is never deleted: it is
an orphan, listed by `kubernetes.orphans` for a person to keep or remove.

**Routes.** A workload's routes are published the way the cluster publishes them
(`route_api`): as Gateway API `HTTPRoute`s attached to the Gateway the cluster names
(`kubernetes.update --gateway <namespace>/<name>`), or as `Ingress`es of its ingress class (the
cluster's setting, else its default class, else its only one). A Gateway class alone is not
enough: without a named Gateway the cluster publishes through Ingress, or not at all. A route
with no hosts answers every host the controller serves. What a controller cannot express is
refused when the plan is made, naming the route and the feature, never dropped:

| Feature | Gateway API | Ingress, ingress-nginx | Ingress, another controller |
|---|---|---|---|
| hosts, path prefix | yes | yes | yes |
| server-sent events | yes | yes (buffering off, long timeouts) | yes |
| body limit | refused | yes (`proxy-body-size`) | refused |
| sign-in before the route | refused | refused | refused |

**TLS.** A cluster's `tls_mode` says how a route's hosts get HTTPS:

| `tls_mode` | What a route with hosts gets |
|---|---|
| `upstream-terminated` | Plain HTTP routes: something in front of the cluster terminates TLS. |
| `cert-manager` (default) | A certificate per Ingress route from cert-manager, through its issuer annotation and a `<route>-tls` Secret: from the cluster's `ClusterIssuer` (`kubernetes.update --cluster-issuer <name>`), else from a namespaced ACME `Issuer ever-one-acme` that Ever One writes in the namespace (HTTP-01 through the route's ingress class) when the installation names an ACME directory (`acme`). |
| `custom-only` | Only uploaded certificates; none can be uploaded in this build, so a host is refused. |

Ever One writes nothing cluster-scoped for TLS and never copies a DNS token into a cluster: a
wildcard host needs the cluster's own DNS-01 `ClusterIssuer`. A host that would get no
certificate (no cert-manager on the cluster, no issuer, `custom-only`) is refused when the plan
is made, with the fix in the message. A route without hosts stays plain HTTP. Removing a route
removes the Secret cert-manager issued for it. Routes on a Gateway use the named Gateway's own
listeners and certificates.

On a cluster that enforces `NetworkPolicy`, a route (and cert-manager's HTTP-01 challenge)
reaches the pods only when the cluster names its route controller's namespaces
(`ingress_namespaces`); with a named Gateway its namespace is the default.

**Scaling.** A process with an `autoscale` policy (`min`, `max` up to 50, `cpu_target_pct`
default 70, optional `memory_target_pct`) gets a `HorizontalPodAutoscaler` (scale-down waits 5
minutes), and its Deployment leaves the replica count to it. The policy needs a target that
claims `autoscaling` (the cluster serves the metrics API); placement refuses it elsewhere. A
process that runs two or more replicas (or whose policy keeps two or more) gets a
`PodDisruptionBudget` that lets one go at a time, so a node drain keeps the rest serving.

**Drift.** Every 5 minutes (job `kubernetes.drift`) Ever One looks at what it wrote on each
cluster: an object another hand changed (a count, an annotation, a container setting) is applied
again and the repair is a `kubernetes.drift` event; what the cluster adds by itself (defaults,
status) is not drift, and the count of a process with an autoscaler belongs to the autoscaler. To
change an object by hand for a while, mark it (or its namespace) `one.ever.co/paused=true`; remove
the mark to hand it back.

**Logs, exec, metrics.** Logs are read from the pods (bounded, resumable after a line). Exec opens
the command in a ready pod over the Kubernetes exec stream (`v5.channel.k8s.io`), through the same
pinned address and credential. Metrics come from the cluster's metrics API (`cpu_millis`,
`memory_bytes`) where the cluster serves it.

**Calling a process.** A smoke check with `via: internal` calls a process at its own address, never
through a route. On a cluster the call goes through the API server's service proxy, to the
process's `Service` port, with the `services/proxy` permission of the RBAC table.
- A process that doesn't run there is refused by name, and so is a port with `expose: none`, since
  other processes can't call it.
- A process with no ready replica answers the API server's 503.
- The answer is capped at 4 MiB.

**Previewing a release.** `kubernetes.render` shows what a release of a resource becomes on an
attached cluster, writing nothing to it: the namespace and every object, rendered with the cluster's
settings as a rollout renders them. The release defaults to the one the resource runs now, the
cluster to the one it is placed on (`?release=`, `?cluster=`, or `--release`, `--cluster`).
`ever-one kubernetes render res_… --out ./manifests` writes one JSON file per object. A release
holds no secret value, so neither does the preview. A refused part of the workload is named, as at
plan.

**Not on clusters yet** (refused by name when a plan is made): volumes, jobs, file mounts, and
secret references resolved at rollout. Internal TLS between processes is not built yet.

### Private app releases

The ordinary workload path still refuses `auth: app`. The control plane can use
`KubernetesTarget::private_app` on an attached, workspace-owned cluster. This is a
Rust adapter. It requires the gateway's policy publisher and test-call provider.
An empty provider slot blocks promotion. The general CLI, GitOps and export
paths do not activate private routes.

Use the installed One service account with managed namespaces, a trusted ingress
controller and a network plugin that enforces both ingress and egress. The server
requires two schedulable nodes and a dedicated PostgreSQL role and schema. The
cluster must support one of these paths.

* Gateway API v1 needs a named, programmed HTTPS listener on port 443, certificate
  references, and a [ReferenceGrant](https://gateway-api.sigs.k8s.io/reference/api-types/referencegrant/)
  for the gateway's front Service. Allow the account to read that Gateway and
  configure the listener to accept routes from the two managed namespaces.
* The Ingress path requires a named ingress-nginx class, a `ClusterIssuer` and an
  admitted TLS certificate for each host. Each Ingress lives beside the gateway.

Pass the approved placement, gateway settings and digest of the verified release
envelope in `PrivateRelease`. The workload must have one process, one TCP port,
one HTTP readiness path and a single exact-host `auth: app` route at `/`. This
path supports 1–32 replicas and private IPv4 pod and Service addresses.

Build the gateway from the checkout root with
`docker build -f deploy/docker/app-gateway/Dockerfile -t ever-app-gateway .`.
The resulting image includes the TLS bridge with its low-port file capability
removed. After the approved image has a registry digest, use the same pinned
image for `Gateway.image` and `Gateway.bridge`. The bridge runs in a separate
container without the database connection or the sealing keys.

1. Review the installation and candidate manifests. Pin both the gateway and Caddy
   images by digest. Caddy binds to loopback in each gateway pod and carries the
   gateway's signed control link to One over HTTPS. Only its front Service is a
   route backend. Its separate key Service is for the apps.
2. Call `prepare()`. Provision the referenced Secret in the gateway namespace.
   The `store` field holds the dedicated PostgreSQL URL and `keys` holds the
   gateway sealing keys. Keep these out of the release and the workload. Use the
   installation's public pin for first contact and register the gateway's control
   identity with One.
3. Call `stage()`. Retry a pending gateway rollout when both replicas are ready.
   A Job must reach the key listener and fail to reach the restricted gateway
   front before the adapter starts app pods. Each release receives a distinct
   internal Service and Deployment.
   The gateway and app occupy separate restricted namespaces. Kubernetes combines
   [network policies](https://kubernetes.io/docs/concepts/services-networking/network-policies/)
   additively, so the adapter rejects another policy or exposed Service in either
   namespace. Keep namespace write access restricted to the installation.
4. Bind the release digest to `candidate().upstream` in the trusted gateway
   test-call provider. Use that address in `AppRoute` with the approved private
   access rules. `check_host()` runs a fresh Job and reports `private_network`.
   A timeout when connecting to each app pod and its Service counts only between
   successful control connections. A refusal or a DNS failure proves nothing.
5. Hold the deployment lease during `promote()`. It repeats isolation, verifies
   the signed and anonymous responses and rechecks the same ready pods, manifests
   and TLS endpoints. Only `Published::Accepted` means the publisher accepted the
   switch. Confirm policy delivery through the control plane. Keep the prior
   release until its retention window ends. Returning to it requires new checks.

The tests use a loopback Kubernetes API fixture and launch both gateway processes
against a disposable PostgreSQL schema. A real controller, network plugin and
policy delivery still need verification on a designated test cluster.

### The kube-sandbox

`tools/kube-sandbox/up.sh <name>` brings up a disposable kind cluster with the Gateway API CRDs,
metrics-server, CloudNativePG, Traefik (the ingress controller, HTTP and HTTPS), cert-manager, a
test ACME server, and a registry holding two builds of the conformance image. Inside the
cluster every host under `routes.test` reaches Traefik, so a route there can be issued a
certificate and called over HTTPS from a pod;
`down.sh <name>` removes it. With its `sandbox.env`:

```bash
export KUBE_SANDBOX_ENV=tools/kube-sandbox/.state/<name>/sandbox.env
cargo test -p ever-one-compute-conformance --features kube-sandbox --test kubernetes
cargo test -p ever-one-plugin-kubernetes sandbox_tests
```

## The shared crates

| Piece | What it does |
|---|---|
| `crates/k8s-apply` | The one Kubernetes API client, and the kubeconfig hardening above. |
| `crates/k8s-render` | The one writer of Kubernetes objects. Holds the fleet render of spec 021 (`fleet_v1`). |
| `hosting` plugin | Applies and deletes a hosted site's objects through `k8s-apply`. |
| `runner-k8s` plugin | Creates, reads and deletes its Jobs and Secrets through `k8s-apply`. |
| `apps` plugin | Re-exports the render from `k8s-render` under its old paths (`ever-one apps render` runs it). |

The requests `hosting` and `runner-k8s` send are byte for byte what they were before the crates
existed, and the render's files are the committed example's. Tests hold both to that.

## The client (`ever-one-k8s-apply`)

Plain REST over the platform's one HTTP stack, objects as JSON values, no generated API types.

| Call | What it sends |
|---|---|
| `Client::apply(path, object)` | A server-side apply: `PATCH <path>?fieldManager=ever-one&force=true`, `Content-Type: application/apply-patch+yaml`, the object as compact JSON. Applying the same object twice changes nothing. |
| `Client::apply_with(path, object, opts)` | The same with options: `dry_run` adds `dryRun=All` (the API server validates and answers what it would store, and stores nothing); `force: false` leaves fields another manager owns. |
| `Client::delete(path)` | `DELETE <path>`. An object that is already gone counts as deleted. |
| `Client::get(path)` | `GET <path>`. A missing object is `None`. |
| `Client::list(path, query, max)` | `GET <path>?limit=500…`, following `continue` pages, at most `max` items (a longer list says it was cut). A collection the cluster does not serve is empty. |
| `Client::list_metadata(path, query, max)` | The same list asking for metadata only (`Accept: application/json;as=PartialObjectMetadataList;g=meta.k8s.io;v=v1`): names, labels and annotations, never an object's data. Discovery reads Helm's release records this way. |
| `Client::call(method, path, body)` | Any other request. Answers the status and the body whatever the status; fails only when the API server was not reached. |

A refusal is a `KubeError::Status` carrying the status, the path and the first 300 characters of the
API server's answer. A server that was not reached is `KubeError::Transport`. Both convert to the
platform's upstream error for the service `kubernetes`.

The client never builds its own HTTP client. The plugin that owns the connection builds it with
`ever-one-outbound`, so it can reach only the hosts the plugin's manifest declares, and hands it to
`Client::new` with the API server's address and the bearer token. The token is never printed; a
connection that signs in with a client certificate has none, and then no `Authorization` header is
sent.

### Connections

`k8s_apply::connect::resolve` reads the two connections `hosting` and `runner-k8s` share:

| Where Ever One runs | Connection |
|---|---|
| In a cluster | The pod's service account: its token, its `ca.crt` and its namespace, at `https://$KUBERNETES_SERVICE_HOST:$KUBERNETES_SERVICE_PORT` (default `kubernetes.default.svc:443`). |
| Outside a cluster, with `api_server` in the plugin's settings | That address, the token from `ONE_K8S_TOKEN`, and a CA the public roots do not cover from `ONE_K8S_CA_CERT` (PEM). |
| Outside a cluster, nothing configured | None: the plugin stays dormant. |

A CA that is not a PEM certificate fails at start, not at the first request. In a cluster
`ONE_K8S_CA_CERT` is not used (the service account's `ca.crt` is trusted) and the plugin says so in
its log.

### Testing against the client

`k8s_apply::testing::FakeApiServer` (cargo feature `testing`) is a stand-in API server on a loopback
port. It records every request (method, path, query, `Content-Type`, `Authorization`, `Accept`, body bytes) and
answers `200 {}`. `answer_with` scripts other answers; `fail_deletes` refuses every delete, like a
cluster that cannot be reached; `serve_tls` serves it over HTTPS with a CA made for it (what a
kubeconfig's `certificate-authority-data` carries). It holds no objects.

## The render (`ever-one-k8s-render`)

Every render in this crate is a pure function: a definition goes in, objects or files come out, and
the same input always gives the same bytes. Nothing in it reads a cluster, a database or the
environment.

`fleet_v1` is the render of [Ever One Apps](https://github.com/ever-co/one/blob/develop/specs/021-container-apps/spec.md): an app manifest
(`ever-app.json`, schema version 1) and an environment give the files of the fleet's GitOps layout.
It moved here from the `apps` plugin. Dev and stage run the environment's tag and carry the Argo CD
Image Updater's annotations. Production carries none, and its images are pinned by digest
(`fleet_v1::pins` reads the digests in the deployment repository). Two tests guard the render:

- The committed render of Acme Shop (`examples/apps/rendered/acme-shop/`) is exactly what the render
  writes, file for file. `UPDATE_GOLDEN=1 cargo test -p ever-one-k8s-render` rewrites it.
- Its input types refuse unknown fields, so a field of a later manifest version cannot reach this
  render. A test plants such fields and shows none gets in.

## Or do it locally

`ever-one apps render <manifest> --env dev|stage|prod|all --out <dir>` writes the same files on your
machine; nothing is applied to a cluster.

Production needs a digest for each image, given once with `--digest <role>=sha256:<digest>` and again
for each release. Without `--digest` a render keeps the digests `--out` holds, and it refuses an image
that has none. Its Argo CD Application has no Image Updater annotation, so nothing moves production
but your commit.
