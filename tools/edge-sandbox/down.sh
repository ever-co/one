#!/usr/bin/env bash
# Removes an edge sandbox: its containers and volumes (label ever.sandbox=<name>), the edge and the
# app gateways the test started (<name>-edge, <name>-app-gateway-<n>, only with the edge's label)
# and its state folder. Safe to run twice. The test's build volumes (ever-one-edge-sandbox-target or
# EDGE_SANDBOX_TARGET_VOLUME, -cargo, -rustup) stay unless EDGE_SANDBOX_DROP_BUILD=1.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
name="${1:?usage: down.sh <name>}"
case "$name" in
  *[!a-z0-9-]* | -* | *- ) echo "edge-sandbox: the name is lowercase letters, digits and dashes" >&2; exit 2 ;;
esac
state="${EDGE_SANDBOX_STATE:-$here/.state}/$name"
export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'

ids="$(docker ps -aq --filter "label=ever.sandbox=$name")"
[ -z "$ids" ] || docker rm -f $ids >/dev/null
edge="$(docker ps -aq --filter "name=^$name-edge\$" --filter "label=ever.edge=caddy")"
[ -z "$edge" ] || docker rm -f $edge >/dev/null
gateways="$(docker ps -aq --filter "name=^$name-app-gateway-" --filter "label=ever.edge=app-gateway")"
[ -z "$gateways" ] || docker rm -f $gateways >/dev/null
vols="$(docker volume ls -q --filter "label=ever.sandbox=$name")"
[ -z "$vols" ] || docker volume rm $vols >/dev/null
if [ "${EDGE_SANDBOX_DROP_BUILD:-0}" = 1 ]; then
  docker volume rm "${EDGE_SANDBOX_TARGET_VOLUME:-ever-one-edge-sandbox-target}" ever-one-edge-sandbox-cargo ever-one-edge-sandbox-rustup >/dev/null 2>&1 || true
fi
rm -rf "$state"
echo "edge-sandbox[$name]: removed" >&2
