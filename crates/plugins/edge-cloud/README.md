# Private edge releases

This controller covers one private, already-owned app, its installed gateway and one candidate version. It has no public route, server registration or default authority. The host applies `MIGRATIONS` to the plugin's PostgreSQL schema. A host without the prerequisites must leave the feature off.

## Host contract

Create a `Controller` for one `Subject` and one attempt. Recreate it after a process restart. The subject identifies the workspace, target, resource, environment and release record. Take the workspace and principal from the authenticated action or the initiating job.

- `Services.auth` checks `edge-cloud:deploy`. A browser account or matching workspace session can approve. A key, assistant, workflow or system actor cannot approve. This first controller implements personal approval only.
- `Authority::current` resolves the trusted server-side release, accepted publisher, retained rollback artifact, deployment, settings, report, permissions and external route probes. Refuse missing evidence. Return SHA-256 digests in lowercase with the `sha256:` prefix. The publisher digest covers the public DER. The envelope digest covers the exact signed attachment. Never construct `Evidence` from client-supplied proofs. Use `ever_one_app_release::verify` on both stored attachments with independent, currently accepted publisher keys. Derive `VerifiedRelease::pair(&candidate, &retained)` and call `candidate.edge_package(&plan)` before opening the provider session. A change to any signed input needs a new review.
- `Authority::running` checks the active H02 program, original actor, deployment step, subject and approval hash together. A program id alone grants nothing.
- `CustomerLedger` executes the controller's single parameterized statement on the named installation's own account database. Use `AccountLedger::new` with that installation's `LedgerAccount`, an installed provider and the edge controller's scoped lender. The Cloudflare driver supports existing D1 ledgers. The fixed statements cover ownership inspection, claim, renewal, settlement and read-only settlement confirmation. An individual action cannot supply SQL or choose a different database. Bind each argument as text, check workspace, connection, account and target, and require exactly zero or one row. The ledger contains `meta`, `records` and `leases` per spec 087. The script record's version, previous release id, region and settings hash must match. Both script and gateway records must be owned. PostgreSQL has no fallback lease.
- A plan with `rollout` must name the reviewed private route and the exact old and new release records. The authority must install a trusted `PrivateProbe` to propose that plan. It must keep the original reviewed baseline available while verifying that each observed provider change belongs to this attempt. Supplying an ordinary upload plan preserves its original approval hash and can only upload.
- The provider session borrows from the `edge-cloud` plugin's bound lender. The host supplies the database ID from its verified installation, the connection and the trusted release resolver. Credentials are borrowed afresh for each ledger operation. Missing tables, multiple results, a rounded generation number and transport failures leave the caller without a confirmed lease.

## Operation

Call `propose` to obtain the plan and display its hash. Pass that exact plan to `approve` from the browser session. A changed input or a plan at least 24 hours old requires a new review. Pass the controller to `EdgeSession::open` with that plan and use `preflight` or `code_upload`. Each call checks ownership and the database clock. A write acquires a 120-second lease and renews it at the next checkpoint after 30 seconds. A lost generation cannot renew. A stopped holder expires without a forced release.

One records a durable reservation before the provider can receive a version. The plan hash is the idempotency key. A reservation, uncertain reply or inactive version blocks another upload to the same script, even through a different plan. The provider call budget is shared per account, with 400 deployment and 200 other calls in a rolling five-minute period. The current bucket counts in full. An HTTP 429 blocks both lanes.

After a restart, call `outcome` with the original hash. `NotSent` means there is no version reservation for that hash. `Unknown` covers an interrupted or ambiguous operation and requires reconciliation. `Uploaded` returns the recorded inactive version. Never infer activation from a receipt. For a rollout, only `Active` confirms the new deployment and version. If the customer ledger write succeeded but the local receipt was lost, do not repeat the upload or switch.

For this case alone, call `reconcile_settlement` on a fresh controller with the same actor, plan and running program. The local record must show a verified switch and healthy traffic. The original authority and approval must still hold. The controller reads the customer ledger before and after new private probes. Both reads must confirm the exact next revision, new release, original holder and unchanged fence. It records only the local receipt. Two reconcilers cannot both commit. This operation never renews a lease, writes the customer ledger or changes traffic. Other interrupted operations stay reserved for separate reconciliation.

## Updating traffic on an existing private script

The host calls `EdgeSession::deploy` only with a separately approved rollout plan. It performs the following sequence.

1. Upload a new version while retaining the approved previous package. Recheck that the previous deployment still serves all traffic.
2. Reserve a stage operation. Deploy the new version at 0% and leave the prior version at 100%. Validate the write response, then read the current deployment, permissions, binding and private settings again.
3. The trusted probe uses the gateway's internal service binding with a version override for the staged call. A 2xx response alone is insufficient. Verify the served version independently, the gateway release and route, delivery to the built-in identity, anonymous refusal and both external denials. Never accept a client override.
4. Only a verified stage can reserve the switch. Re-read the stage, then set the candidate to 100%. Repeat the checks without an override. Update the customer record under the original ownership, release, revision and lease generation. Consume the plan and write the final receipt.

### Gateway order

Construct `GatewayObserver` from the worker installation's confirmed control key, policy revision, gateway program, workspace signer, approved route and health path. Attach the same `ProbeHub` as the authenticated control link. Include `GatewayObserver::pin()` in `PrivateRollout.gateway_pin` and return that observer from the authority. The controller checks the enrollment before any provider mutation. Changing the route, signer, enrollment or policy requires new approval. The private rollout approval format is now v2. Earlier private approvals cannot be reused. Upload-only plans retain their original format.

The observer uses `ProbeHub::bind_edge_at` on the confirmed worker enrollment and policy. The signed target names the plan hash, script, deployment, candidate version, gateway version and stage. The gateway must already have the same private App, host, check path and service binding in force. A staged check adds a version selector to the internal fetch. A live check uses the normal traffic policy. The gateway strips client selectors and caller-supplied probe ids. At each phase, the first signed order tests anonymous access. It must return 401 or 403 before a second order can carry the built-in service identity. That order needs a different id and a 2xx response.

`BindingReply` includes the signed order's unique id for matching the provider's recorded invocation. It does not certify the serving version. The host must verify that separately and test both external addresses before allowing the rollout to proceed.

### Independent invocation evidence

Install the target's `AccountLedger` as `Services.invocations` as well as the ledger. The same workspace, connection, provider, target and actor checks apply to its separate observations. The Cloudflare driver uses a bounded [telemetry query](https://developers.cloudflare.com/api/observability/telemetry/methods/query/) for a single gateway order. Filters include the script, invocation event type and fresh probe id. No filter selects the expected version. One checks the returned account, method, private URL, status, timestamp and marker, then compares the [runtime version](https://developers.cloudflare.com/workers/observability/logs/workers-logs/#invocation-logs) with the verified candidate. After the public checks, One rereads both deployments. It requires the same App deployment id, exact split, plan annotation and single gateway version. A valid but delayed log for a superseded deployment cannot confirm the release. The driver returns only the version or a bounded error. Raw event data can contain private headers and must never be logged.

A missing record can be ingestion delay. One waits at most 50 seconds for that same invocation, charging each read to the account budget. A wrong version, ambiguous record, missing permission or missing evidence stops the release. A rate limit blocks both lanes. This also applies during reconciliation.

The host must independently verify that the account already provides unsampled invocation records with the required fields, that the health request invokes the worker, and that retention and redaction meet the workspace policy. This code never enables logging. A directly served static asset can lack invocation evidence and must stay on hold. Live field availability, naming and ingestion latency still need a controlled account test before enablement.

### Checks from outside

After the invocation matches a single provider event, One reads the account subdomain and the script's two visibility switches. Both switches must be off. One constructs the standard address and the [version address](https://developers.cloudflare.com/workers/versions-and-deployments/version-urls/) from validated labels and the observed version prefix. An unexpected provider suffix stops the check.

A separate public-only HTTP client checks the root and the approved health path on both addresses without credentials. It sends no service identity, follows no redirects and ignores proxy settings. Only an explicit 404 or 410 at every path passes alongside the provider configuration checks. Timeouts, DNS errors, redirects, access challenges and other replies are inconclusive. An installation with no provable public address remains on hold. This check covers the standard and current version names. Do not infer the status of custom aliases, deployment URLs or separate environments from it.

## Interrupted traffic changes

After an interrupted rollout, check the durable outcome. A failed health check after a switch can leave the new version live. For an unresolved final ledger write, first try the read-only settlement check above. For an unresolved traffic change with a verified upload, pass a fresh controller to `EdgeSession::recover_traffic` with the original principal, program and plan. The customer must still recognize the same unexpired holder and fence. The controller checks the current authorization and release inputs on every call.

| Last durable checkpoint | Next permitted operation |
| --- | --- |
| Verified upload, no stage reserved | Stage the recorded version once |
| Stage reserved or reply lost | Read the active deployment. Require the exact plan annotation, previous version at 100% and candidate at 0%. Repeat the private probes before reserving activation |
| Tested stage | Require the same deployment id and rerun the stage checks |
| Activation reserved or reply lost | Read the current deployment and confirm the exact plan and candidate at 100%. Repeat the live probes before settling |
| Healthy, no settlement | Confirm the same live id and repeat the live checks. Advance only the original customer revision |

One never retries a reserved traffic write. An absent, foreign or mismatched deployment, a missing proof, an expired lease or an unverified upload leaves the script on hold. An approved rollback requires uploading the retained package as a new version. This controller does not perform an automatic rollback.

Production enablement still needs the host's trusted proof service, reconciliation of other interrupted operations, recovery and release sequencing. No browser, command line or provider response may stand in for the proof service. First deployment, shared dispatch, state-class changes and gateway provisioning are outside this update path.

## Isolated verification

Run `cargo test --locked -p ever-one-plugin-edge-cloudflare` to exercise the D1 and worker HTTP contracts against a loopback server. The ledger test checks the exact endpoint and text parameters, isolation across workspaces, targets and accounts, scoped loans, malformed replies, redirects and the single-attempt rule. This does not provision a database or send traffic to a cloud account.

Use a fresh disposable PostgreSQL instance listening on a private Unix socket, with the current OS user authorized in the test database named `postgres`. Set `ONE_EDGE_TEST_SOCKET` to that directory. Run `cargo test --locked -p ever-one-plugin-edge-cloud -- --ignored --test-threads=1`. The suite exercises both probe gates, four signed orders and the final ledger write. A test peer signs replies through the real link router. The worker execution and account evidence are simulated in this controller test. It applies the plugin migrations there, opens fresh pools to verify recovery, and uses an in-memory SQLite account ledger for the customer-side statements. No provider credentials are needed.
