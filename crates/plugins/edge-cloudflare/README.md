# Private version uploads

This crate implements the Cloudflare side of preflight and inactive version upload for an existing app (H66, spec 087). Building the crate creates no account, endpoint or deployment. The server does not register it yet.

## Calling it from the controller

1. Verify the signed release with the workspace's accepted publisher key. Retain the signed record and original S6 manifest and blobs. The provider reopens them by the approved digest. Signature verification and trust policy belong to the controller.
2. Build an `UploadPlan` from the account ledger, current settings, approved release, retained rollback package and refreshed capability report. Obtain approval for its hash. Bind any workspace rule to the same hash. A plan expires after 24 hours.
3. Install an `EdgeControl` backed by the authoritative account ledger. Check the actor, active program, ownership, private network proof, live settings and all plan inputs at each checkpoint. This includes proving there are no public zone routes, independently checking the public addresses from outside, and verifying that the previous package remains recoverable. Stop on any unknown. A control that just echoes the plan hash is unsafe.
4. Open an `EdgeSession` with that control, `Cloudflare::new()`, the caller's principal and the `edge-cloud` plugin's bound `CredentialLender`. The connected `cloudflare` account must supply a `token` field. Supply `EdgeUse::Read` for preflight or `EdgeUse::Write(program_id)` for a deployment. Each session consumes one lend and one operation. Call `plan.checked_package(&candidate)` before opening either session. The candidate must be verified by `ever_one_app_release::verify` on the server.
5. On each `Before`, charge the shared deployment budget of 400 calls per five minutes. Honor account-wide blocks from HTTP 429 across both budget lanes. Reserve the plan hash atomically before a version upload. A missing reply, cancelled operation or lost fence leaves the reservation unresolved. Reconcile against provider state before another attempt. The version message carries the plan hash. Persist `Verified(version)` under the same fence.

The controller, its persisted budget and lease, and the gateway installation are prerequisites. The loopback fixtures substitute for them in tests. No production fallback exists.

## Scope of the receipt

The provider reads the [public and preview switches](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/subdomain/methods/get/), [custom domains](https://developers.cloudflare.com/api/resources/workers/subresources/domains/methods/list/), [active deployments](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/deployments/methods/list/) and [version bindings](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/versions/methods/get/). It requires the pinned gateway's service binding to the owned app and a single serving version. It refuses to overwrite a live version with other settings or bindings.

[Asset sessions](https://developers.cloudflare.com/workers/static-assets/direct-upload/) upload only requested hashes. Static apps pin the compatibility date to 2025-04-01 and send no code. Workers use the document's date and module entry. A Worker with files receives only its own `ASSETS` binding. Packages requiring migrations, unresolved marks, unprepared settings, additional services or other unsupported runtime features stop locally.

Only the [version upload endpoint](https://developers.cloudflare.com/api/resources/workers/subresources/scripts/subresources/versions/methods/create/) receives code. `Uploaded` means a candidate exists and the observed deployment still serves the old version. No deployment, even a zero-percent deployment, has been requested. The H67 probe, activation, rollback and first installation require separate controller operations. A rollback must use a fresh version made from the retained package.

## Local verification

Run `cargo test --locked -p ever-one-account-api -p ever-one-plugin-edge-cloudflare`. The fixtures use a loopback listener with a recording lender and synthetic tokens. No cloud account is needed.
