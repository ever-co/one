#!/usr/bin/env bash
# Removes an S3 sandbox and its directory: bash tools/s3-sandbox/down.sh <name>
set -euo pipefail
name="${1:?usage: down.sh <name>}"
docker rm -f "s3-sandbox-$name" >/dev/null 2>&1 || true
rm -rf "${TMPDIR:-/tmp}/s3-sandbox-$name"
