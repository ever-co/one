#!/usr/bin/env bash
# kube-sandbox: a disposable Kubernetes cluster for one test run (spec 028 / H07).
#
#   tools/kube-sandbox/up.sh <cluster-name>      # e.g. one-ci-4711
#   tools/kube-sandbox/down.sh <cluster-name>
#
# What `up` leaves behind, all of it named after the cluster and removed by `down`:
#   - a kind cluster (one node, in Docker) with the add-ons of $KUBE_SANDBOX_ADDONS
#     (default: gateway-api metrics-server cnpg traefik cert-manager pebble);
#   - a registry container on the cluster's Docker network, holding two builds of the
#     conformance image (tools/conformance-image);
#   - a state folder ($KUBE_SANDBOX_STATE/<cluster-name>, default tools/kube-sandbox/.state/…):
#       sandbox.env   what a test reads (API server, CA file, token file, the two image digests)
#       ca.crt, token the cluster's CA and a service-account token for Ever One
#       kubeconfig    the cluster's admin kubeconfig, used by these scripts only
#
# It never reads or writes ~/.kube/config and never touches another cluster: every kubectl call
# runs inside the cluster's own node container.
#
# Needs: bash, curl, docker. Downloads the pinned kind binary into tools/kube-sandbox/.bin once.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=versions.env
. "$here/versions.env"

cluster="${1:?usage: up.sh <cluster-name>}"
case "$cluster" in
  *[!a-z0-9-]* | -* | *- ) echo "kube-sandbox: the cluster name is lowercase letters, digits and dashes" >&2; exit 2 ;;
esac
addons="${KUBE_SANDBOX_ADDONS:-gateway-api metrics-server cnpg traefik cert-manager pebble}"
state="${KUBE_SANDBOX_STATE:-$here/.state}/$cluster"
registry="$cluster-registry"
node="$cluster-control-plane"
say() { echo "kube-sandbox[$cluster]: $*" >&2; }

# ── the kind binary ───────────────────────────────────────────────────────────────────────────
case "$(uname -s)" in
  Linux*)               kind_asset=kind-linux-amd64;   kind_sum="$KIND_SHA256_LINUX_AMD64";   kind="$here/.bin/kind" ;;
  MINGW*|MSYS*|CYGWIN*) kind_asset=kind-windows-amd64; kind_sum="$KIND_SHA256_WINDOWS_AMD64"; kind="$here/.bin/kind.exe" ;;
  *) echo "kube-sandbox: no pinned kind binary for $(uname -s)" >&2; exit 2 ;;
esac
if [ ! -x "$kind" ]; then
  say "downloading kind $KIND_VERSION"
  mkdir -p "$here/.bin"
  curl -fsSL -o "$kind.download" "https://github.com/kubernetes-sigs/kind/releases/download/$KIND_VERSION/$kind_asset"
  echo "$kind_sum  $kind.download" | sha256sum -c - >/dev/null || { rm -f "$kind.download"; echo "kube-sandbox: the kind binary does not match its pinned checksum" >&2; exit 1; }
  mv "$kind.download" "$kind"
  chmod +x "$kind"
fi

# On Git Bash, Docker and kind are Windows programs: hand them Windows paths, and keep MSYS from
# rewriting the container-side paths of `docker exec`.
native() { if command -v cygpath >/dev/null 2>&1; then cygpath -m "$1"; else echo "$1"; fi; }
export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'
kubectl() { docker exec -i "$node" kubectl --kubeconfig /etc/kubernetes/admin.conf "$@"; }

mkdir -p "$state"

# ── the cluster ───────────────────────────────────────────────────────────────────────────────
if docker inspect "$node" >/dev/null 2>&1; then
  say "the cluster exists already; reusing it"
else
  say "creating the cluster ($KIND_NODE_IMAGE)"
  cat > "$state/kind.yaml" <<EOF
kind: Cluster
apiVersion: kind.x-k8s.io/v1alpha4
nodes:
  - role: control-plane
    image: $KIND_NODE_IMAGE
# The node pulls from the sandbox's registry by its container name: containerd reads one
# hosts.toml per registry from this folder (written below).
containerdConfigPatches:
  - |-
    [plugins."io.containerd.grpc.v1.cri".registry]
      config_path = "/etc/containerd/certs.d"
EOF
  "$kind" create cluster --name "$cluster" --config "$(native "$state/kind.yaml")" \
    --kubeconfig "$(native "$state/kubeconfig")" --wait 180s >&2
fi

# ── the registry, reachable from the node by its container name ──────────────────────────────
if ! docker inspect "$registry" >/dev/null 2>&1; then
  say "starting the registry"
  docker run -d --restart=no --name "$registry" --network kind -p 127.0.0.1::5000 "$REGISTRY_IMAGE" >/dev/null
fi
push_port="$(docker port "$registry" 5000/tcp | head -1 | sed 's/.*://')"
# containerd pulls from it over plain HTTP.
docker exec "$node" sh -c "
  set -e
  d=/etc/containerd/certs.d/$registry:5000
  mkdir -p \$d
  printf '[host.\"http://$registry:5000\"]\n  capabilities = [\"pull\", \"resolve\"]\n' > \$d/hosts.toml
  if ! containerd config dump 2>/dev/null | grep -q 'config_path *= *.*/etc/containerd/certs.d'; then
    echo 'kube-sandbox: this node image does not read /etc/containerd/certs.d' >&2
    exit 1
  fi
"

# ── the conformance image, two builds ─────────────────────────────────────────────────────────
# The image is pushed from inside the node, over the cluster's Docker network: a Docker daemon
# that runs in a VM (Docker Desktop) cannot reach a port published on the host's loopback. The
# digest is read back from the registry, through its published port, by this script.
manifest_types='application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.docker.distribution.manifest.v2+json'
for build in v1 v2; do
  ref="$registry:5000/conformance:$build"
  say "building and pushing the conformance image ($build)"
  docker build -q --build-arg BUILD="$build" -t "$ref" "$(native "$here/../conformance-image")" >/dev/null
  "$kind" load docker-image "$ref" --name "$cluster" >/dev/null 2>&1
  docker exec "$node" ctr -n k8s.io images push --plain-http "$ref" "$ref" >/dev/null
  digest="$(curl -fsSI -H "Accept: $manifest_types" "http://127.0.0.1:$push_port/v2/conformance/manifests/$build" \
    | tr -d '\r' | sed -n 's/^[Dd]ocker-[Cc]ontent-[Dd]igest: *//p')"
  case "$digest" in sha256:*) ;; *) echo "kube-sandbox: no digest for $ref" >&2; exit 1 ;; esac
  eval "digest_$build=\$digest"
done

# ── the build step's stand-in (spec 032 / H11) ────────────────────────────────────────────────
# `builder-kubernetes`' executor conformance runs its build pods with this image in the step's
# place (tools/build-standin), beside the real rootless BuildKit; pushed the same way.
ref="$registry:5000/build-standin:v1"
say "building and pushing the build step's stand-in"
docker build -q -t "$ref" "$(native "$here/../build-standin")" >/dev/null
"$kind" load docker-image "$ref" --name "$cluster" >/dev/null 2>&1
docker exec "$node" ctr -n k8s.io images push --plain-http "$ref" "$ref" >/dev/null
digest_standin="$(curl -fsSI -H "Accept: $manifest_types" "http://127.0.0.1:$push_port/v2/build-standin/manifests/v1" \
  | tr -d '\r' | sed -n 's/^[Dd]ocker-[Cc]ontent-[Dd]igest: *//p')"
case "$digest_standin" in sha256:*) ;; *) echo "kube-sandbox: no digest for $ref" >&2; exit 1 ;; esac

# ── add-ons ───────────────────────────────────────────────────────────────────────────────────
# Forced, so a second run on the same cluster re-applies an add-on the run before patched.
apply_url() { curl -fsSL "$1" | kubectl apply --server-side --force-conflicts -f - >/dev/null; }
for addon in $addons; do
  case "$addon" in
    gateway-api)
      say "add-on: Gateway API CRDs $GATEWAY_API_VERSION"
      apply_url "https://github.com/kubernetes-sigs/gateway-api/releases/download/$GATEWAY_API_VERSION/standard-install.yaml"
      kubectl wait --for=condition=Established --timeout=120s crd/httproutes.gateway.networking.k8s.io >/dev/null
      ;;
    metrics-server)
      say "add-on: metrics-server $METRICS_SERVER_VERSION"
      apply_url "https://github.com/kubernetes-sigs/metrics-server/releases/download/$METRICS_SERVER_VERSION/components.yaml"
      # A kind node's kubelet serves a certificate its own cluster does not sign.
      kubectl -n kube-system patch deployment metrics-server --type=json \
        -p '[{"op":"add","path":"/spec/template/spec/containers/0/args/-","value":"--kubelet-insecure-tls"}]' >/dev/null
      ;;
    cnpg)
      say "add-on: CloudNativePG $CNPG_VERSION"
      apply_url "https://raw.githubusercontent.com/cloudnative-pg/cloudnative-pg/release-${CNPG_VERSION%.*}/releases/cnpg-$CNPG_VERSION.yaml"
      ;;
    cert-manager)
      say "add-on: cert-manager $CERT_MANAGER_VERSION"
      apply_url "https://github.com/cert-manager/cert-manager/releases/download/$CERT_MANAGER_VERSION/cert-manager.yaml"
      ;;
    pebble)
      say "add-on: Pebble ($PEBBLE_IMAGE), a test ACME server for cert-manager"
      kubectl wait --for=jsonpath='{.status.phase}'=Active --timeout=120s namespace/cert-manager >/dev/null
      sed "s|PEBBLE_IMAGE|$PEBBLE_IMAGE|" "$here/addons/pebble.yaml" | kubectl apply --server-side -f - >/dev/null
      curl -fsSL "https://raw.githubusercontent.com/letsencrypt/pebble/$PEBBLE_VERSION/test/certs/pebble.minica.pem" > "$state/acme-ca.pem"
      ;;
    traefik)
      say "add-on: Traefik ($TRAEFIK_IMAGE), ingress class traefik"
      sed "s|TRAEFIK_IMAGE|$TRAEFIK_IMAGE|" "$here/addons/traefik.yaml" | kubectl apply --server-side -f - >/dev/null
      # Every host under routes.test resolves, inside the cluster, to Traefik's service: a route
      # with such a host is reachable from a pod, and cert-manager's HTTP-01 self check passes.
      if ! kubectl -n kube-system get configmap coredns -o jsonpath='{.data.Corefile}' | grep -q 'routes\\.test'; then
        kubectl -n kube-system get configmap coredns -o yaml \
          | sed 's/^\( *\)ready$/&\n\1rewrite stop name regex (.+)\\.routes\\.test\\.$ traefik.traefik.svc.cluster.local. answer auto/' \
          | kubectl apply -f - >/dev/null
        kubectl -n kube-system rollout restart deployment/coredns >/dev/null
      fi
      ;;
    *) echo "kube-sandbox: unknown add-on \`$addon\`" >&2; exit 2 ;;
  esac
done
for addon in $addons; do
  case "$addon" in
    metrics-server) kubectl -n kube-system rollout status deployment/metrics-server --timeout=300s >/dev/null ;;
    cnpg)           kubectl -n cnpg-system rollout status deployment/cnpg-controller-manager --timeout=300s >/dev/null ;;
    traefik)
      kubectl -n traefik rollout status deployment/traefik --timeout=300s >/dev/null
      kubectl -n kube-system rollout status deployment/coredns --timeout=300s >/dev/null
      ;;
    cert-manager)
      for d in cert-manager cert-manager-webhook cert-manager-cainjector; do
        kubectl -n cert-manager rollout status "deployment/$d" --timeout=300s >/dev/null
      done
      ;;
    pebble)         kubectl -n cert-manager rollout status deployment/pebble --timeout=300s >/dev/null ;;
  esac
done

# ── Ever One's own access: a service account and a token ─────────────────────────────────────
say "creating Ever One's service account"
kubectl apply --server-side -f - >/dev/null <<'EOF'
apiVersion: v1
kind: Namespace
metadata:
  name: ever-one-system
  labels:
    one.ever.co/managed: "true"
---
apiVersion: v1
kind: ServiceAccount
metadata:
  name: ever-one
  namespace: ever-one-system
---
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRoleBinding
metadata:
  name: ever-one-sandbox
roleRef:
  apiGroup: rbac.authorization.k8s.io
  kind: ClusterRole
  name: cluster-admin
subjects:
  - kind: ServiceAccount
    name: ever-one
    namespace: ever-one-system
EOF
kubectl -n ever-one-system create token ever-one --duration=24h > "$state/token"
docker exec "$node" cat /etc/kubernetes/pki/ca.crt > "$state/ca.crt"
api_port="$(docker port "$node" 6443/tcp | head -1 | sed 's/.*://')"

cat > "$state/sandbox.env" <<EOF
KUBE_SANDBOX_CLUSTER=$cluster
KUBE_SANDBOX_API_SERVER=https://127.0.0.1:$api_port
KUBE_SANDBOX_CA_FILE=$(native "$state/ca.crt")
KUBE_SANDBOX_TOKEN_FILE=$(native "$state/token")
KUBE_SANDBOX_NODE=$node
KUBE_SANDBOX_REGISTRY=$registry:5000
KUBE_SANDBOX_IMAGE_REPOSITORY=conformance
KUBE_SANDBOX_IMAGE_V1=$digest_v1
KUBE_SANDBOX_IMAGE_V2=$digest_v2
KUBE_SANDBOX_BUILD_STANDIN_IMAGE=$registry:5000/build-standin@$digest_standin
KUBE_SANDBOX_ADDONS="$addons"
KUBE_SANDBOX_CURL_IMAGE=$CURL_IMAGE
EOF
if [ -f "$state/acme-ca.pem" ]; then
  cat >> "$state/sandbox.env" <<EOF
KUBE_SANDBOX_ACME_SERVER=https://pebble:14000/dir
KUBE_SANDBOX_ACME_CA_FILE=$(native "$state/acme-ca.pem")
EOF
fi
if kubectl -n kube-system get configmap coredns -o jsonpath='{.data.Corefile}' | grep -q 'routes\\.test'; then
  echo "KUBE_SANDBOX_ROUTE_DOMAIN=routes.test" >> "$state/sandbox.env"
fi
say "ready: $(native "$state/sandbox.env")"
echo "$(native "$state/sandbox.env")"
