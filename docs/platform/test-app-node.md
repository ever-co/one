# Verify a signed App on a standalone node

Use the [signed install launcher](test-app-gitops.md) with a disposable Linux
guest running `ever-node`. This mode exercises the real node adapter, command
link and engine. It creates a new test account, server and development project.
The server fixture uses a fresh socket-only PostgreSQL cluster and a private
network namespace. The guest has no external network interface.

Build the launcher inputs as described in the linked guide. Use a matched CLI
that supports signed releases, project placement and static readiness probes.
Start the isolated guest driver described below and point `exchange` at its
fresh private directory. The launcher does not provision guests.

```sh
python3 scripts/test-app-gitops.py --test-binary "$test_bin" \
  --router "$(command -v ever)" --one "$(command -v ever-one)" \
  --node --exchange "$exchange" --build-in-guest
```

By default the CLI previews and installs on one explicit target. To exercise
selection by group, add `--node-group` with a CLI supporting
`ever one app targets --server-group NAME`. Use a new guest and exchange for
each run. The fixture labels its own test server and creates a group matching
that label. The CLI must find just that node and include the group constraint
in the plan without an explicit target ID.

## Offline guest driver

1. Run QEMU with `-nic none`, a disposable disk, an accurate guest clock and
   a dedicated virtio serial port backed by `$exchange/agent.sock`. Create
   the exchange directory with mode 0700. Use a test-only guest agent state
   directory, a compatible container engine socket and the node's edge proxy.
   When starting Caddy directly, use the same admin endpoint as One's
   container bootstrap, `unix//run/ever-edge/admin.sock`. A different spelling
   through a symlink can remove the active socket during a configuration reload.
   Keep the registry and both build and runtime stores inside the guest.
2. Connect a guest-side peer to the serial port. The launcher's
   `test-app-node-link.py` exchanges frames with a four-byte network-order
   header of two unsigned 16-bit integers, channel and payload length. Channel
   zero carries a single bootstrap frame for this temporary server. Pass its
   contents directly to `ever-node connect` as `ONE_AGENT_TOKEN`. Never log
   the token or write it to the exchange. Set `ONE_AGENT_LINK=ws` and direct
   `ONE_AGENT_URL` to a guest-only loopback listener. Forward each connection
   through a distinct channel from 1 to 31. Length 65535 opens a connection,
   zero closes one and lengths 1 to 16384 carry bytes. The host peer connects
   only to this fixture's loopback server. It never interprets node commands.
3. Follow the [guest build exchange](test-app-gitops.md#build-the-signed-upload-in-the-guest)
   through the registry receipt. Configure a guest-only mirror of
   `registry.builds.test` for the node engine. Start with a separate runtime
   store containing no App image. Let the deployed agent pull and start the
   workload. The driver must not create that container.
4. Verify the registry served the manifest and layer to that engine. Inspect
   exactly one running container labelled `ever.managed=true`. Check the
   container's IP and port in Caddy's active reverse proxy upstreams. Fetch `/`,
   `/health.json` and `/ever-app.css` on its private HTTP port 8080. Publish
   `node-result.json` by atomic rename with these fields.

| Field | Observation |
| --- | --- |
| `resource` | Container label `ever.resource` |
| `release` | Container label `ever.release` |
| `digest` | Running OCI image manifest digest including `sha256:` |
| `registryPull` | Boolean confirmed by registry requests |
| `http` | Map from `index.html`, `health.json` and `ever-app.css` to lowercase hex SHA-256 of each HTTP response body |

Keep the node connected through the end of the CLI replay. Shut down the guest
and discard its private state when the launcher exits. The test rejects missing
and incorrect plan approvals before creating any resources. It requires a
healthy linked node, a ready deployment with the observed generation, a repeat
install returning unchanged and exact matches for the release, resource, digest
and HTTP bodies.

## What this verifies

The deployment controller obtains route hashes only from acknowledged node
scope generations. Earlier records without receipts remain unknown until a
fresh apply. A refresh that drops a previously served host invalidates that
route's hash. The node still checks readiness for the running process.

This is a single-node test using a signed release file and an offline build
executor. Registry control-plane metadata and grants use fixtures. Direct
container HTTP checks do not establish public DNS, trusted TLS, external
ingress, registry authorization, multi-node placement or production capacity.
