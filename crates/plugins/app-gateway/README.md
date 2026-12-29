# Gateway policy service

Build One with `cargo build --locked --bin ever-one --features ever-one-server/plugin-app-gateway`.
The plugin is opt-in. It contributes the gateway tables, a publisher for signed policy
documents, the `app-gateway.publish` program and the control link under
`/v1/app-gateway/link/`. Use an origin without credentials or a path for
`ONE_PUBLIC_URL`. Each control request must prove possession of the installed
gateway's key. A browser session or One API key cannot substitute for that proof.

The service expects a provisioned gateway, a workspace policy key backed by the
configured secrets service and an authorized caller that owns the route. Starting
One does not provision any of these. The automatic static deployment flow cannot
expose private apps through this plugin.

### Reviewing a release

The trusted deployment program calls `AppPublisher::review` with the verified route,
package and signed attachment digests, real environment ID and program ID. It keeps the returned scoped
publisher for this stage. When an App requests wider rights, the response names
a pending question. People with the required environment permission can read
`GET /v1/approvals/inbox/{id}` and decide from a browser session. See the
[review protocol](../../../specs/090-app-services/plan.md).

While holding the deployment lease, call `private_probes` on that publisher with
the trusted installation settings. A new private App can be tested before it has
a published route. Its host must be unused and free of any gateway hold. A check
for an existing App must also fit its effective policy. The publisher checks the
latest report for readiness, pins the enrolled control key and policy version,
and rechecks the enrollment and any required approval before and after each
test. The approval is spent only on promotion.

Run the signed-in check and the anonymous check against the same staged release.
The signed-in request uses a service identity limited to that App, environment,
version, method and declared check path. The anonymous request must be denied.
The check never registers a route for browser traffic. The gateway returns only
an outcome, status, elapsed time and response hash to the control plane.

Each result travels through a separate signed `POST /v1/app-gateway/link/probe`.
The original gateway, program digest, current policy version and single-use
order must all match. Keep the link and its in-flight orders on one process.
Timeouts, restarts or missing confirmations leave the release unverified.
During upgrades, older gateways can still send activity reports. A result in a
report cannot satisfy a test. Upgrade both ends of the link before promoting
a release that requires private checks.

Use the scoped publisher and the question ID for promotion. The publisher checks
the specific gateway, route, previous grants and signed release, then consumes the
decision through the approval service before signing. Each plugin writes
through its own database role. If signing fails after consumption, request a
fresh decision before repeating the change. An ID alone gives no rights. A pending
sign-in change holds the new version off the route. Other pending changes retain the old access policy until approval.

Run `cargo test -p ever-one-plugin-app-gateway -p ever-one-app-gateway-link`
with `DATABASE_URL` set to a disposable PostgreSQL instance for the database
tests. With the feature enabled, `scripts/test-app-link-server.py` also checks
that the assembled HTTP server returns 401 on a policy request without a proof.

### Test a private first installation

On Linux, use an unprivileged account, a disposable PostgreSQL instance selected
by `DATABASE_URL` and an operator-verified Caddy executable at the absolute path
`EVER_TEST_CADDY`. Run from the repository root.

```sh
cargo build --locked -p ever-one-app-gateway-server --bin ever-app-gateway
export EVER_TEST_GATEWAY="${CARGO_TARGET_DIR:-$PWD/target}/debug/ever-app-gateway"
cargo test --locked -p ever-one-plugin-app-gateway install::local::tests -- --ignored --test-threads=1
```

All three cases use a private socket for the candidate and a real gateway process.
One starts with ordinary member access. Another requests wider rights and uses
an isolated approvals test double to exercise pending, withdrawn and consumed
decisions. A third creates and verifies a signed container release, then uses
the release workflow with an isolated target fixture. It checks loss of the
placement lease before staging and after both probes pass. A retry must pass
fresh checks before publication.

Each case checks ordinary traffic before and after the signed test, publication,
policy confirmation, recovery and restart. The fixture runs a local HTTP
service in place of pulling a container image. These cases do not verify an
upgrade that shares a route with a live release.

## Receive local restrictions

The server gateway signs `POST /v1/app-gateway/link/changes` with its enrolled control key. The regular link proof covers the gateway, key, audience, method, exact target, nonce, time and body hash. The service checks the workspace from the last accepted signed policy against the active enrollment under lock. Each batch carries at most 32 entries and the number and random ID immediately before them, omitted for a history starting at one. The [wire types](../../contracts/app-gateway/src/changes.rs) define the identifiers and actions.

| Response | Meaning |
| --- | --- |
| 204 | The whole batch was stored or was already present with identical content. |
| 400 or 401 | Invalid target, body or proof. |
| 409 | Enrollment changed, the history is inconsistent, or an app and environment cannot be matched to this gateway. |
| 503 | The service is unavailable. The gateway retries. |

Delivery never starts a publication. The next normal publication folds every removal, suspension and app closure into the signed policy. The signed `localSeen` marker covers only a contiguous prefix whose effects that policy actually represents. A withdrawn app has no entry to acknowledge. Its closure still applies when it returns. A local resume or session termination cannot be represented as a control-plane authorization. Later restrictions still apply past either action.

A history stays bound to its gateway, workspace and target. Rotating the gateway key preserves it. Issuing a policy to a replacement gateway on the same target is refused while the prior history needs reconciliation. Local person IDs never authorize workspace actions or create workspace members. See the [administrator guide](../../app-gateway-server/ADMIN.md) for what the gateway enforces.
