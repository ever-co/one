# edge-sandbox

A local ACME server for the node edge's tests (spec 027 / H06). The agent's
`edge` module starts a real Caddy against it and runs the edge conformance scenarios, an HTTP-01
issuance, the admin-socket check, a wiped node's kept certificate, and the `platform` gate
through the agent's gate socket (A-H06-14). CI's `node-sandbox` job runs them on every change to
the agent, the edge crates or this folder, with `EDGE_SANDBOX_COPY=1`: its engine does not see the
job's paths, so `test.sh` copies the checkout and the state into volumes instead of binding them.

Test infrastructure only. Nothing here is linked into or shipped with Ever One.

## What you get

```bash
tools/edge-sandbox/up.sh edge-h06
tools/edge-sandbox/test.sh edge-h06
tools/edge-sandbox/down.sh edge-h06
```

Everything runs on the container engine's host network, as the edge does on a node:

- `<name>-dns`: challenge DNS ([pebble-challtestsrv](https://github.com/letsencrypt/pebble),
  MPL-2.0); every name resolves to `127.0.0.1`.
- `<name>-acme`: [Pebble](https://github.com/letsencrypt/pebble) (MPL-2.0), a test ACME server.
  It validates HTTP-01 on the edge's HTTP port and resolves names through `<name>-dns`.
- The volumes `<name>-run` and `<name>-data`: the edge's run directory (its admin socket) and its
  data directory, shared by the test container and the Caddy container the test starts
  (`<name>-edge`, labelled `ever.edge=caddy`).
- A state folder, `tools/edge-sandbox/.state/<name>/` (or `$EDGE_SANDBOX_STATE/<name>/`):
  `sandbox.env` (the ports, the ACME directory, the volumes) and `pebble-ca.pem` (the CA of the
  ACME directory's own TLS certificate).

Ports: `EDGE_SANDBOX_PORT_BASE` (default 18000) + 80 (the edge's HTTP), + 443 (its HTTPS),
+ 140 (the ACME directory), + 150 (ACME management), + 53 (DNS), + 55 (DNS management), + 200 to
209 (the layer-4 scenarios' node ports; scenario 7's Postgres on + 208).

With `EDGE_SANDBOX_EDGE_IMAGE` naming an image built from `deploy/docker/edge/Dockerfile`, the
edge runs with its modules on and the layer-4 scenarios run too. Among them is scenario 7: a
Postgres (`POSTGRES_IMAGE` in `versions.env`, as `<name>-postgres`) with a TLS certificate, and
`psql` with `sslmode=verify-full` reaching it in two ways:

- through a passthrough route by SNI, with `sslnegotiation=direct`;
- through a route of its own without TLS at the edge.

Both containers carry the sandbox's label.

### The node's app gateway (spec 088)

`EDGE_SANDBOX_GATEWAY=1 test.sh <name> app_gateway` first builds the app gateway's program
(`ever-app-gateway`) and its seeding helper (`node-seed`, an example of `ever-one-app-gateway-server`
that writes a pin, sealing keys and a store with one document and one signed-in person). The test
then runs the agent's own gateway module against the sandbox's Caddy:

- Caddy made again with the edge's group (a made-up gid; the test's own `group` and `passwd` files);
- the gateway's program from the build volume in `RUST_IMAGE`, as the gateway's user with the edge's
  group, its state in the volume `<name>-gateway`;
- an `app` route answering 503 before the gateway serves, then the notes through the gateway and the
  inner listener, the caller's forged fields gone, and the inner listener reached by the edge's group
  only (`curl` in a container of another group is refused);
- two switches while eight clients send without a pause: no request lost, the generations before
  gone with their sockets, and the store's daily copy at the program's first minute.

`test.sh` runs `cargo test -p ever-one-runner-agent -p ever-one-edge-caddy edge` in a Linux
toolchain container (the agent's admin client is unix-only) on the host network, with the
engine's socket, the sandbox's volumes, the checkout read-only and two build volumes of its own
(`ever-one-edge-sandbox-target`, or `EDGE_SANDBOX_TARGET_VOLUME`, and `ever-one-edge-sandbox-cargo`),
one test at a time.

`down.sh` removes the containers and volumes labelled `ever.sandbox=<name>`, the `<name>-edge`
container and the `<name>-app-gateway-<n>` containers when they carry the edge's label, and the state
folder; nothing else. It is safe to run
twice. `EDGE_SANDBOX_DROP_BUILD=1` also removes the build volumes.

## Rules it keeps

- Every image is pinned by digest in `versions.env` (Caddy's in the agent, which starts it).
- No public ACME directory is ever asked: the tests' states name the sandbox's directory.
- Objects are found by their label or exact name; nothing else on the engine is touched.
