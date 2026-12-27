# S3 sandbox

A real S3 implementation for the backup destination conformance (spec 036 / H15, A-H15-1): SeaweedFS
(Apache-2.0, test-only, pinned in `versions.env`) in one container on this machine's Docker engine,
with one bucket and one test identity, listening on `127.0.0.1`.

The in-repo S3 double (`crates/provisioner-mocks`) runs the same suite in every unit run. The
sandbox catches what a double cannot: a real server's XML, its signing checks, its multipart and
ranged reads.

```bash
export S3_SANDBOX_ENV="$(bash tools/s3-sandbox/up.sh dev)"
cargo test -p ever-one-plugin-backup-s3 --lib -- sandbox --nocapture
bash tools/s3-sandbox/down.sh dev
```

- `up.sh <name> [port]` starts the container (port 18333 by default), makes the bucket and prints
  the path of `sandbox.env` (endpoint, region, bucket and the test keys).
- `down.sh <name>` removes the container and its directory.
- Without `S3_SANDBOX_ENV` the sandbox test is skipped with a message.
- Nothing is mounted from this machine, so it also runs on an engine that does not see this
  machine's paths (a CI job in a container, the `s3-sandbox` job of `ci.yml`).
