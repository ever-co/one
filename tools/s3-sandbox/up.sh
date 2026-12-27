#!/usr/bin/env bash
# The S3 sandbox (spec 036 / H15, A-H15-1): a real S3 implementation, SeaweedFS (Apache-2.0,
# test-only), in one container on this machine's Docker engine, with one bucket and one test
# identity. Prints the path of its `sandbox.env`; `S3_SANDBOX_ENV` names it for
#
#   cargo test -p ever-one-plugin-backup-s3 --lib -- sandbox
#
# Usage: bash tools/s3-sandbox/up.sh <name> [port]   (port 18333 by default, on 127.0.0.1)
#
# Nothing is mounted from this machine: the configuration goes in through an environment
# variable, so an engine that does not see this machine's paths (a CI job in a container) works the same.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=versions.env
. "$here/versions.env"

name="${1:?usage: up.sh <name> [port]}"
port="${2:-18333}"
container="s3-sandbox-$name"
dir="${TMPDIR:-/tmp}/s3-sandbox-$name"
mkdir -p "$dir"

# Test values, not secrets: the sandbox listens on loopback and holds nothing.
access="s3-sandbox-access"
secret="s3-sandbox-secret-not-a-secret"
region="us-east-1"
bucket="ever-one-sandbox"
config="{\"identities\":[{\"name\":\"sandbox\",\"credentials\":[{\"accessKey\":\"$access\",\"secretKey\":\"$secret\"}],\"actions\":[\"Admin\",\"Read\",\"Write\",\"List\",\"Tagging\"]}]}"

docker rm -f "$container" >/dev/null 2>&1 || true
docker pull -q "$SEAWEEDFS_IMAGE" >/dev/null
docker run -d --name "$container" -p "127.0.0.1:$port:8333" -e "S3_CONFIG=$config" \
  --entrypoint sh "$SEAWEEDFS_IMAGE" -c \
  'printf "%s" "$S3_CONFIG" > /tmp/s3.json && exec weed server -dir=/data -ip=127.0.0.1 -ip.bind=0.0.0.0 -master.volumeSizeLimitMB=64 -volume.max=16 -s3 -s3.port=8333 -s3.config=/tmp/s3.json' \
  >/dev/null

# Ready when the bucket can be made (a signed CreateBucket; an existing one answers 409).
made=""
for _ in $(seq 1 90); do
  code="$(curl -s -o /dev/null -w '%{http_code}' -X PUT --aws-sigv4 "aws:amz:$region:s3" \
    --user "$access:$secret" "http://127.0.0.1:$port/$bucket" || true)"
  if [ "$code" = "200" ] || [ "$code" = "409" ]; then
    made=1
    break
  fi
  sleep 1
done
if [ -z "$made" ]; then
  echo "the S3 sandbox did not come up (last answer: ${code:-none})" >&2
  docker logs --tail 50 "$container" >&2 || true
  exit 1
fi

cat > "$dir/sandbox.env" <<EOF
S3_SANDBOX_ENDPOINT=http://127.0.0.1:$port
S3_SANDBOX_REGION=$region
S3_SANDBOX_BUCKET=$bucket
S3_SANDBOX_ACCESS_KEY=$access
S3_SANDBOX_SECRET_KEY=$secret
EOF
if command -v cygpath >/dev/null 2>&1; then
  cygpath -m "$dir/sandbox.env"
else
  echo "$dir/sandbox.env"
fi
