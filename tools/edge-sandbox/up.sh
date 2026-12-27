#!/usr/bin/env bash
# edge-sandbox: a local ACME server for the node edge's tests (spec 027 / H06).
#
#   tools/edge-sandbox/up.sh <name>      # e.g. edge-h06
#   tools/edge-sandbox/test.sh <name>    # the agent's edge tests on a real Caddy
#   tools/edge-sandbox/down.sh <name>
#
# Everything runs on the container engine's host network, as the edge does on a node:
#   - <name>-dns   challenge DNS (pebble-challtestsrv): every name resolves to 127.0.0.1;
#   - <name>-acme  Pebble, a test ACME server, validating HTTP-01 on the edge's HTTP port;
#   - the volumes <name>-run and <name>-data: the edge's run directory (admin socket) and data
#     directory, shared by the test container and the Caddy container the test starts
#     (<name>-edge);
#   - a state folder ($EDGE_SANDBOX_STATE/<name>, default tools/edge-sandbox/.state/<name>):
#       sandbox.env   what a test reads (ports, the ACME directory, the volumes)
#       pebble-ca.pem the CA of the ACME directory's own TLS certificate
#
# Ports: EDGE_SANDBOX_PORT_BASE (default 18000) + 80 (edge HTTP), + 443 (edge HTTPS), + 140 (ACME
# directory), + 150 (ACME management), + 53 (DNS), + 55 (DNS management), + 200 to 209 (the
# layer-4 scenarios' node ports).
#
# Every object carries the label ever.sandbox=<name>; down.sh removes them and nothing else.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=versions.env
. "$here/versions.env"

name="${1:?usage: up.sh <name>}"
case "$name" in
  *[!a-z0-9-]* | -* | *- ) echo "edge-sandbox: the name is lowercase letters, digits and dashes" >&2; exit 2 ;;
esac
base="${EDGE_SANDBOX_PORT_BASE:-18000}"
state="${EDGE_SANDBOX_STATE:-$here/.state}/$name"
say() { echo "edge-sandbox[$name]: $*" >&2; }
native() { if command -v cygpath >/dev/null 2>&1; then cygpath -m "$1"; else echo "$1"; fi; }
export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'

http=$((base + 80))
https=$((base + 443))
acme=$((base + 140))
acme_mgmt=$((base + 150))
dns=$((base + 53))
dns_mgmt=$((base + 55))
label="ever.sandbox=$name"
mkdir -p "$state"

for v in "$name-run" "$name-data"; do
  docker volume inspect "$v" >/dev/null 2>&1 || docker volume create --label "$label" "$v" >/dev/null
done

if ! docker inspect "$name-dns" >/dev/null 2>&1; then
  say "challenge DNS on :$dns"
  docker run -d --name "$name-dns" --label "$label" --network host "$CHALLTESTSRV_IMAGE" \
    -defaultIPv4 127.0.0.1 -defaultIPv6 "" -dnsserver ":$dns" -doh "" -http01 "" -https01 "" \
    -tlsalpn01 "" -management ":$dns_mgmt" >/dev/null
fi

if ! docker inspect "$name-acme" >/dev/null 2>&1; then
  say "ACME directory on https://localhost:$acme/dir (HTTP-01 on :$http)"
  printf '%s\n' \
    '{ "pebble": {' \
    "  \"listenAddress\": \"0.0.0.0:$acme\", \"managementListenAddress\": \"0.0.0.0:$acme_mgmt\"," \
    '  "certificate": "test/certs/localhost/cert.pem", "privateKey": "test/certs/localhost/key.pem",' \
    "  \"httpPort\": $http, \"tlsPort\": $https, \"ocspResponderURL\": \"\"," \
    '  "externalAccountBindingRequired": false, "keyAlgorithm": "ecdsa",' \
    '  "retryAfter": { "authz": 1, "order": 1 } } }' >"$state/pebble-config.json"
  docker create --name "$name-acme" --label "$label" --network host \
    -e PEBBLE_VA_NOSLEEP=1 -e PEBBLE_WFE_NONCEREJECT=0 \
    "$PEBBLE_IMAGE" -config /test/config/sandbox.json -dnsserver "127.0.0.1:$dns" >/dev/null
  docker cp "$(native "$state/pebble-config.json")" "$name-acme:/test/config/sandbox.json"
  docker cp "$name-acme:/test/certs/pebble.minica.pem" "$(native "$state/pebble-ca.pem")"
  docker start "$name-acme" >/dev/null
fi

{
  echo "EDGE_SANDBOX_NAME=$name"
  echo "EDGE_SANDBOX_HTTP_PORT=$http"
  echo "EDGE_SANDBOX_HTTPS_PORT=$https"
  echo "EDGE_SANDBOX_ACME_DIRECTORY=https://localhost:$acme/dir"
  echo "EDGE_SANDBOX_ACME_MANAGEMENT=https://localhost:$acme_mgmt"
  echo "EDGE_SANDBOX_RUN_VOLUME=$name-run"
  echo "EDGE_SANDBOX_DATA_VOLUME=$name-data"
} >"$state/sandbox.env"
say "ready"
echo "$state/sandbox.env"
