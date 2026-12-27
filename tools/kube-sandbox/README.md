# kube-sandbox

A disposable Kubernetes cluster for one test run (spec 028 / H07). The Kubernetes target adapter
runs the compute conformance suite against it, locally and in CI.

Test infrastructure only. Nothing here is linked into or shipped with Ever One.

## What you get

```bash
tools/kube-sandbox/up.sh one-ci-4711
```

- A [kind](https://kind.sigs.k8s.io/) cluster named `one-ci-4711`: one node, inside Docker, at the
  Kubernetes version pinned in `versions.env`.
- Add-ons (set `KUBE_SANDBOX_ADDONS` to change the list; default
  `gateway-api metrics-server cnpg traefik cert-manager pebble`): the Gateway API CRDs,
  metrics-server, the CloudNativePG operator, Traefik as the ingress controller (ingress class
  `traefik`, the default; HTTP on port 80 and HTTPS on 443 of its service `traefik/traefik`; inside
  the cluster every `*.routes.test` host resolves to that service, `KUBE_SANDBOX_ROUTE_DOMAIN`),
  cert-manager, and Pebble, a test ACME server
  (MPL-2.0, test-only) that accepts every challenge; `sandbox.env` then names its directory
  (`KUBE_SANDBOX_ACME_SERVER`) and its CA (`KUBE_SANDBOX_ACME_CA_FILE`). `up.sh` can run again on a
  running cluster to add or refresh add-ons.
- A registry container (`one-ci-4711-registry`) on the cluster's Docker network, holding two builds
  of the conformance image (`tools/conformance-image`) and the build step's stand-in
  (`tools/build-standin`, below). The node pulls from it by digest.
- A service account for Ever One (`ever-one` in `ever-one-system`) and a token for it.
- A state folder, `tools/kube-sandbox/.state/one-ci-4711/` (or `$KUBE_SANDBOX_STATE/one-ci-4711/`):

  | File | What it is |
  |---|---|
  | `sandbox.env` | What a test reads: the API server's address, the CA file, the token file, the registry, the two image digests, the stand-in's image (`KUBE_SANDBOX_BUILD_STANDIN_IMAGE`). `up.sh` prints its path as its last line. |
  | `ca.crt`, `token` | The cluster's CA and the service account's token (24 hours). |
  | `kubeconfig` | The cluster's admin kubeconfig. Used by these scripts only. |

```bash
tools/kube-sandbox/down.sh one-ci-4711
```

removes that cluster, its registry and its state folder, and nothing else. It is safe to run twice.

## Rules it keeps

- It never reads or writes `~/.kube/config`. Every `kubectl` call runs inside the cluster's own node
  container, so no other cluster or context on the machine can be touched.
- `down.sh` removes a node container only when it carries kind's label for that cluster name.
- Everything it downloads is pinned in `versions.env`; the kind binary is checked against its
  published SHA-256 before it runs. It lands in `tools/kube-sandbox/.bin/` (ignored by Git).

## Running the conformance suite against it

```bash
env_file="$(tools/kube-sandbox/up.sh one-dev-1 | tail -1)"
KUBE_SANDBOX_ENV="$env_file" cargo test -p ever-one-compute-conformance --features kube-sandbox --test kubernetes
KUBE_SANDBOX_ENV="$env_file" cargo test -p ever-one-plugin-kubernetes sandbox_tests
tools/kube-sandbox/down.sh one-dev-1
```

Without `KUBE_SANDBOX_ENV` the plugin's sandbox tests are skipped with a message, and the
conformance crate's Kubernetes tests are not built without the feature: they need a real cluster.

## Needs

`bash`, `curl`, `docker` (with BuildKit). On Windows, run it from Git Bash with Docker Desktop.
About 2.5 GB of disk for the node image and the add-ons' images, and about 2 GB of memory while
the cluster runs.

## The build step's stand-in

`tools/build-standin` (busybox and a script) runs in a build pod in place of `ever-one-builder`,
for `builder-kubernetes`' executor conformance (`crates/plugins/builder-kubernetes/tests/kube_sandbox.rs`,
spec 032 / H11). It plays the script each job carries as its build argument
`EVER_STANDIN_SCRIPT` (base64): log lines, a `pushed` event and the outcome, as the real build step
prints them, beside the real rootless BuildKit of the pod. Run the suite with:

```bash
KUBE_SANDBOX_ENV=tools/kube-sandbox/.state/<name>/sandbox.env \
  cargo test -p ever-one-plugin-builder-kubernetes --test kube_sandbox
```

## The conformance image

`tools/conformance-image` is the one program the suite deploys (spec 024): a static
binary that answers `GET /ready` on port 8080, writes two lines when it starts, ends at once on
`SIGTERM`, behaves as `EVER_CONFORMANCE_BEHAVIOR` says (`healthy`, `probe-fails`, `crash-loop`),
and is also `echo`, `cat` and `printenv` when called by those names. The image holds nothing else.
`up.sh` builds it twice (`BUILD=v1`, `BUILD=v2`): the two digests are what "update the image" moves
between.
