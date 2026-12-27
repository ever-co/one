#!/usr/bin/env bash
# Builds the node sandbox image (spec 025 / H04): `ever-node` on Debian 12, run against the Docker
# host's engine. Prints the image name. NODE_SANDBOX_IMAGE overrides the tag.
set -euo pipefail

root="$(cd "$(dirname "$0")/../.." && pwd)"
image="${NODE_SANDBOX_IMAGE:-ever-one/node-sandbox:local}"
# Git Bash on Windows: hand Docker native paths.
if command -v cygpath >/dev/null 2>&1; then
  export MSYS_NO_PATHCONV=1
  root="$(cygpath -m "${root}")"
fi
DOCKER_BUILDKIT=1 docker build -f "${root}/tools/node-sandbox/Dockerfile" -t "${image}" "${root}" >&2
echo "${image}"
