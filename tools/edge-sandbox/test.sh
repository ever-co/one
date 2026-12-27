#!/usr/bin/env bash
# Runs the agent's edge tests against a real Caddy in the sandbox `up.sh <name>` made: in a Linux
# toolchain container on the engine's host network, with the engine's socket, the sandbox's run
# and data volumes, the checkout read-only, and build volumes of its own
# (ever-one-edge-sandbox-target, -cargo, -rustup; down.sh keeps them unless
# EDGE_SANDBOX_DROP_BUILD=1).
#
#   tools/edge-sandbox/test.sh <name> [cargo test filter, default `edge`]
#
# EDGE_SANDBOX_CLIPPY=1 runs Clippy on the edge crates and the agent first (Linux-only code).
# EDGE_SANDBOX_EDGE_IMAGE=<image> runs the edge from that image instead of the stock Caddy, with its
# modules on: one built from deploy/docker/edge/Dockerfile (`docker build -t <image>
# deploy/docker/edge`), so the layer-4 scenarios run too (decision 16), scenario 7 among them
# (`psql` to a TLS Postgres on a node port, versions.env's POSTGRES_IMAGE).
# EDGE_SANDBOX_COPY=1 copies the checkout and the sandbox's state into a volume instead of binding
# them, for an engine that does not see this machine's paths (CI's in-cluster engine).
# EDGE_SANDBOX_GATEWAY=1 builds the app gateway's program and its seeding helper first, and runs the
# node's app gateway beside the edge (spec 088) from the build volume, in RUST_IMAGE.
# EDGE_SANDBOX_TARGET_VOLUME=<volume> builds in that volume instead of ever-one-edge-sandbox-target
# (one builder per build folder: a lane of its own keeps its own).
# EDGE_SANDBOX_SEED_CARGO=<registry dir> copies a local crate cache (…/.cargo/registry) into the
# cargo volume once, so a slow link fetches only what it lacks.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=versions.env
. "$here/versions.env"
name="${1:?usage: test.sh <name> [filter]}"
filter="${2:-edge}"
state="${EDGE_SANDBOX_STATE:-$here/.state}/$name"
root="$(cd "$here/../.." && pwd)"
native() { if command -v cygpath >/dev/null 2>&1; then cygpath -m "$1"; else echo "$1"; fi; }
export MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*'
[ -f "$state/sandbox.env" ] || { echo "edge-sandbox: run up.sh $name first" >&2; exit 2; }

if [ -n "${EDGE_SANDBOX_SEED_CARGO:-}" ]; then
  docker run --rm -v ever-one-edge-sandbox-cargo:/dst -v "$(native "$EDGE_SANDBOX_SEED_CARGO"):/seed:ro" \
    "$RUST_IMAGE" sh -c 'mkdir -p /dst/cache /dst/index && cp -rn /seed/cache/. /dst/cache/ && cp -rn /seed/index/. /dst/index/'
fi

packages="-p ever-one-runner-agent -p ever-one-edge-caddy -p ever-one-edge-api"
target_volume="${EDGE_SANDBOX_TARGET_VOLUME:-ever-one-edge-sandbox-target}"
steps="cargo test --locked $packages $filter -- --test-threads=1"
gateway_env=""
if [ "${EDGE_SANDBOX_GATEWAY:-0}" = 1 ]; then
  steps="cargo build --locked -p ever-one-app-gateway-server --bin ever-app-gateway --example node-seed && $steps"
  docker volume inspect "$name-gateway" >/dev/null 2>&1 \
    || docker volume create --label "ever.sandbox=$name" "$name-gateway" >/dev/null
  gateway_env="-e EDGE_SANDBOX_GATEWAY_PROGRAM=/target/debug/ever-app-gateway
    -e EDGE_SANDBOX_GATEWAY_SEED=/target/debug/examples/node-seed
    -e EDGE_SANDBOX_GATEWAY_IMAGE=$RUST_IMAGE -e EDGE_SANDBOX_GATEWAY_STATE_VOLUME=$name-gateway
    -e EDGE_SANDBOX_TARGET_VOLUME=$target_volume -v $name-gateway:/sandbox/gateway"
fi
if [ "${EDGE_SANDBOX_CLIPPY:-0}" = 1 ]; then
  steps="rustup component add clippy && cargo clippy --locked $packages --all-targets -- -D warnings && $steps"
fi

src="$(native "$root"):/src:ro"
sandbox_state="$(native "$state"):/sandbox/state:ro"
if [ "${EDGE_SANDBOX_COPY:-0}" = 1 ]; then
  # The checkout (without its build output) and the state go in by copy, through the engine's API.
  docker volume inspect "$name-src" >/dev/null 2>&1 \
    || docker volume create --label "ever.sandbox=$name" "$name-src" >/dev/null
  docker volume inspect "$name-state" >/dev/null 2>&1 \
    || docker volume create --label "ever.sandbox=$name" "$name-state" >/dev/null
  holder="$(docker create -v "$name-src:/src" -v "$name-state:/sandbox/state" "$RUST_IMAGE" true)"
  tar -C "$root" --exclude=./target --exclude=./node_modules --exclude=./.git -cf - . \
    | docker cp - "$holder:/src"
  docker cp "$(native "$state")/." "$holder:/sandbox/state"
  docker rm "$holder" >/dev/null
  src="$name-src:/src"
  sandbox_state="$name-state:/sandbox/state"
fi

docker run --rm --network host --label "ever.sandbox=$name" \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v "$src" \
  -v "$target_volume:/target" -v ever-one-edge-sandbox-cargo:/usr/local/cargo/registry \
  -v ever-one-edge-sandbox-rustup:/usr/local/rustup \
  -v "$name-run:/sandbox/run" -v "$name-data:/sandbox/data" \
  -v "$sandbox_state" \
  --env-file "$(native "$state/sandbox.env")" \
  -e EDGE_SANDBOX_ACME_CA_FILE=/sandbox/state/pebble-ca.pem \
  -e EDGE_SANDBOX_EDGE_IMAGE="${EDGE_SANDBOX_EDGE_IMAGE:-}" \
  -e EDGE_SANDBOX_POSTGRES_IMAGE="$POSTGRES_IMAGE" \
  -e ONE_ENGINE_SOCKET=/var/run/docker.sock $gateway_env \
  -e RUSTUP_TOOLCHAIN="$RUST_TOOLCHAIN" \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 \
  -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-8}" \
  -w /src "$RUST_IMAGE" sh -c "$steps"
