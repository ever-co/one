#!/usr/bin/env bash
# kube-sandbox: removes what `up.sh <cluster-name>` made, and nothing else: that cluster, its
# registry container and its state folder. Safe to run twice.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cluster="${1:?usage: down.sh <cluster-name>}"
case "$cluster" in
  *[!a-z0-9-]* | -* | *- ) echo "kube-sandbox: the cluster name is lowercase letters, digits and dashes" >&2; exit 2 ;;
esac
state="${KUBE_SANDBOX_STATE:-$here/.state}/$cluster"
case "$(uname -s)" in
  Linux*) kind="$here/.bin/kind" ;;
  *)      kind="$here/.bin/kind.exe" ;;
esac
native() { if command -v cygpath >/dev/null 2>&1; then cygpath -m "$1"; else echo "$1"; fi; }

# Only a cluster this tool made: its node container carries kind's cluster label.
if docker inspect "$cluster-control-plane" >/dev/null 2>&1; then
  label="$(docker inspect --format '{{index .Config.Labels "io.x-k8s.kind.cluster"}}' "$cluster-control-plane")"
  if [ "$label" != "$cluster" ]; then
    echo "kube-sandbox: $cluster-control-plane is not a kind node of \`$cluster\`; leaving it alone" >&2
    exit 1
  fi
  if [ -x "$kind" ]; then
    "$kind" delete cluster --name "$cluster" --kubeconfig "$(native "$state/kubeconfig")" >&2
  else
    docker rm -f -v "$cluster-control-plane" >/dev/null
  fi
fi
if docker inspect "$cluster-registry" >/dev/null 2>&1; then
  docker rm -f -v "$cluster-registry" >/dev/null
fi
rm -rf "$state"
echo "kube-sandbox[$cluster]: removed" >&2
