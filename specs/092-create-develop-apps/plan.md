# Creation plan

Keep template expansion, content identities and prompt text in `crates/starters`. This library has no network or filesystem authority. Its caller supplies a name, template and explicit access choice. It returns validated files or an error. The CLI alone owns local writes, Git, the gateway process and `.ever/` state.

Use the existing plugin action registry for `app-studio` and the plugin's own `p_app_studio` schema. Store the workspace, author, session kind, starter identity, state, limits and expiry. Enforce quotas under a workspace lock. Pin templates to the specific content selected by the author. A request to start a software agent is a separate action from a template selection. Permission to create templates must never imply permission to spend money.

## Local worker settings

`dev settings` uses the worker's existing validated runtime declarations and private input reader. A write accepts one prompted name and, for set, one line of redirected input. Check that the input and staging file are ignored by Git. Hold a lock on the owned `.ever` directory, validate the original file and worker again, write and sync a private sibling, then replace the file atomically. Keep unrelated lines intact. Report presence only. No management command starts a worker. The running preview already watches for valid changes.

## Private template selection

Compile the server with `plugin-app-studio` to add these routes. The optional `app-studio` configuration accepts `enabled`, `person_limit` (1–20) and `workspace_limit` (1–200). With `enabled: false`, there are no Studio actions or routes. Offline authoring and installs are independent of this plugin.

| Action below `app-studio` | HTTP below `/v1/app-studio` | Permission |
| --- | --- | --- |
| `settings.get` | GET `/settings` | `app-studio:read` |
| `prompts.get` | GET `/prompts/{name}` for build or setup | `app-studio:read` |
| `templates.list` | GET `/templates` | `app-studio:read` |
| `templates.get` | GET `/templates/{template_id}?name=notes` | `app-studio:read` |
| `sessions.create` | POST `/sessions` | `app-studio:create` |
| `sessions.get` | GET `/sessions/{id}` | `app-studio:read` |
| `sessions.list` | GET `/sessions` with optional `before` cursor | `app-studio:read` |
| `sessions.cancel` | POST `/sessions/{id}/cancel` | `app-studio:create` |

Both transports call the same handlers. Create takes `workspace_id`, a ULID `request_key`, `kind: template`, `template_id`, `name` and `digest` from the preview. Cancel takes `workspace_id` and the session ID from the path or action input. Readers see their own choices. With `app-studio:manage` the same checks extend to other authors. List returns up to 50 sessions and the next cursor.

Creation serializes the per-author and workspace checks in PostgreSQL. Replaying a request for the same author and selection returns its current state, including cancellation or expiry. Conflicting reuse fails. The audit includes the decision, session ID, template and content digest. Reads calculate expiry against the database clock. Opening writes a new local project from bundled files only after checking the name, workspace, private template, state and digest. A session has no background work to resume and no managed copy of the user's files.

The registered actions have no ability to change settings, run models, accept findings, grant rights or approve a release. The prompts contain bundled text only. Spending and managed previews need separate controls and a durable program.

## Reading a private deployment's access list

`app-studio.rights.get` and POST `/v1/app-studio/rights` take a subject with `workspace_id`, `resource` and `deployment`. For this private installation the signed-in requester needs `app-studio:read` and the existing deployment permission on the resource. The action registry invokes `deployments.bundle_review` as that same person with a fixed read decision. The owner reopens the signed release, checks the current placement and supplies the App route. Hash its complete S1 rights with `hash_rights`. A purpose supplied by the author is displayed separately from the platform sentence.

POST `/v1/app-studio/rights/seen` takes the subject plus `package`, `rights_hash` and `placement_hash`. It is only available to a human in a browser with a proof less than 15 minutes old, checked again after the release read. Recompute the page before recording. Use the database clock, the authenticated account and the App ID of the reviewed route. A repeated request creates no additional record or audit event. Store neither purposes nor sentences in the journal. This receipt confers no authority to deploy, trust a publisher or approve an access request.

## Repository inspection

The deploy flow reads the tree at the resolved commit through the source reader. Give the canonical App reader first access to a regular `.works/works.yml` within the detector's file, byte and time limits. A different explicit kind can proceed to ordinary detection on the same listing and budget. A malformed document, an incomplete listing, linked metadata or a selection among additional Apps requires review.

For an App, store a digest, version, runtime classification, public default, issue codes and locations. Keep the document, provider identifiers, commands and input values out of the report. The initial result has no guesses or verified targets. The plan carries the findings, has zero operations and blocks creation. The first generic deployment checks the actual commit again before transferring that pinned revision to the pipeline. A changed branch cannot bypass the document gate.

The optional GitHub public reader uses the existing host registry and GitHub read methods with a fixed API origin. The account connection surface stays dormant. No credentials or per-workspace host overrides are accepted. A server with a configured connection continues to use its existing provider.

## Later delivery

Use the existing source, preview, approval and deployment owners. Store the grant review against the immutable package and access comparison. Neither a prompt nor a session is an approval. Delivery of a signed GitHub release stays independent of Studio and catalogue membership.

Test the shared package and router offline, then the live browser surface with a network-isolated test workspace. Run integration checks against disposable PostgreSQL databases, the existing target adapters and isolated node and Kubernetes workloads. Reserve production changes for operator approval.
