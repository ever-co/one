# Test a signed App install on a GitOps target

Run this opt-in test on Linux as a regular user with Python 3, PostgreSQL's `initdb` and
`pg_ctl`, and Bubblewrap with unprivileged user namespaces enabled. Use a matching
`ever` router and `ever-one` build that supports signed releases, project placement
and internal Services for cluster targets. From the repository root, build and run
the test with the default server features.

```sh
cargo build --locked -p ever-one-server --bin ever-one
test_bin=$(cargo test --locked -p ever-one-server --bin ever-one --no-run --message-format=json |
  python3 -c 'import json,sys
for record in map(json.loads, sys.stdin):
    if record.get("executable") and record["target"]["name"] == "ever-one" and record["profile"]["test"]:
        print(record["executable"])')
python3 scripts/test-app-gitops.py --test-binary "$test_bin" \
  --router "$(command -v ever)" --one "${CARGO_TARGET_DIR:-target}/debug/ever-one"
```

The launcher creates a fresh PostgreSQL cluster on a private Unix socket, an empty
home and a loopback-only network namespace. The assembled One server accepts actual
HTTP requests and runs the normal worker. Test-only accounts, API credentials and
a publisher key expire with the temporary directory. No kubeconfig, existing
database, repository or registry access is required.

The CLI creates and signs a public starter and uses the signed file offline.
The test refuses missing and mismatched approvals before any resource exists,
then approves the reviewed plan for a development project. The build executor
retrieves the leased upload with the build-step downloader, verifies its digest
and compares every static file. A separate approval merges the resulting
Kustomize proposal in the in-memory Git host. The test checks the observed release,
generation, target, build and repeat install.

## Optional offline guest

By default the registry and build executor are fixtures and the TLS API returns
synthetic Kubernetes objects. To exercise a separately managed **disposable offline**
guest, pass `--exchange` with a fresh private directory shared with its test driver.
Keep that driver independent of host cluster configuration.

1. Preload the guest with a static image of the same starter. Put its OCI manifest
   digest in `digest.txt` and its three served files in `image-files/`. Only after
   checking the checkout against those files can the executor return that digest.
2. Wait for the test to atomically create `proposal.json`, a map of repository
   paths to file contents. Apply the merged Kustomize folder under `apps/` to the
   guest unchanged. The guest can alias its imported image to the exact reference
   in the Deployment.
3. Check rollout and HTTP responses through the Pod and Service. Atomically write
   `result.json` as a JSON array containing only the Deployment, ReplicaSet and
   Pod from that namespace. Keep credentials and unrelated objects out of the
   exchange. The CLI's normal five-minute deadline still applies.

The TLS fixture serves this snapshot to One's actual Kubernetes observer.
The prebuilt control checks the proposed workload and observed rollout.
The Git host remains a fixture, and the guest driver performs the apply step
normally handled by a GitOps controller.

## Build the signed upload in the guest

For a fresh build, pass both `--exchange` and `--build-in-guest`. Replace step 1
above with this exchange. Use a disposable guest with no external network,
a pinned local static base and a loopback-only OCI registry. Only the base
can be preloaded. Keep the application image out of both container stores.

1. Wait for `request.json`. Its `build`, `repository` and `tags` identify the
   exact output. The build-step downloader and detector have prepared
   `context/Dockerfile`, optional `context/Dockerfile.dockerignore` and
   `context/public/`. Keep the job, checkout URL and credentials off the relay.
2. Build the unchanged recipe with the local base, push the requested tags,
   and verify the returned manifest digest against the registry. Produce an
   SPDX inventory for this build. Atomically write `receipt.json` containing
   the original `request` object, `digest` as `sha256:<hex>`, and `spdx` as
   the inventory object. The test executor waits for this receipt before
   reporting the image to the build controller.
3. Use a guest-only mirror for `registry.builds.test` pointing to the private
   registry. Follow steps 2 and 3 above, letting the kubelet pull the proposed
   image by digest. The launcher checks the running container image ID,
   ownership chain, release and readiness.

This mode uses an isolated test executor in the registered test builder slot.
The platform registry metadata and grants are fixtures. The external driver
provides the actual image build, inventory, push, pull and HTTP checks.
The test covers a single Linux amd64 starter and makes no production builder,
registry authentication or supply chain attestation claims.
