# Plan H68: App document and release

**Spec:** [spec.md](./spec.md). Ids are `<prefix>_<ULID>`; this spec adds no new prefix: a release is `rel_`, a deployment and a build keep theirs, a package is its digest. Times are UTC.

## Independent release profile

Implement the [profile](independent-releases.md) in layers. Use the existing build detector for local drafts and the shared document reader for validation. Keep package authentication in a library shared by the installer and controllers. The GitHub adapter transports one signed attachment. The local library stores verified releases by digest and selects a version through an atomic receipt. Deployment reuses the platform's source leases, placement checks, approval and observed release state. A target adapter owns its provider requests and probes. Each layer has separate [acceptance checks](independent-tasks.md).

For an explicit registry destination, use the existing OCI client with a dedicated short-lived grant or anonymous access. The release library separates the signed identity into one `application/vnd.ever.app.release.v1+json` statement. It retains schema, repository, tag, digest, optional image and signature and omits the manifest and blobs. Put the statement in a single layer of an artifact of that type. Its subject is the original S6 manifest. Use the native referrers API. When the registry lacks that API, read the OCI referrers index at `sha256-HEX`, preserve existing descriptors, update only that index with an HTTP precondition and verify its digest. Require serialized writers on registries that ignore preconditions. Never assign a version tag. On read check the signature against the requested digest, publisher and origin before requesting the configuration and layers. Reconstitute the canonical attachment for the same verification, inspection and install paths as a local file.

An author can include an optional second layer, `application/vnd.ever.app.records.v1+json`, on the same referrer. Sign a separate, domain-specific message over provenance, manifest parts and notices. This allows time and version information to change without changing the package. Check every received record against the current release and publisher. Keep notice text in the explicitly requested file and summarize with hashes in the report. Raw inputs and the checkout stay outside the record. An image or prebuilt output supplied by an author still needs its own build provenance.

For private Apps store the signature reference and the attachment, publisher and document digests together under `source.private_app`. Retain both the signature and `source.package` during registry cleanup. Require an owning deployment. Read the original pins through the workspace release catalogue when the controller rechecks the workload. Check ordinary commands before allocating a deployment and again when resolving a queued rollout. The marker restricts use of the release. Authenticating the bytes, confirming the operator and checking the live gateway are independent requirements.

Register primary node and attached cluster adapters in the keyed `PrivateAppHosts` contract. The deployments plugin joins the authenticated candidate to an independent installation. That installation supplies the home resource on a node, or the pre-provisioned gateway and ingress settings on a cluster. Check identity before asking the adapter to plan. Keep the concrete target inside the returned deployment. Recovery reopens the plan through the same plugin binding and repeats the existing readiness and approval checks. No generic GitOps or pool adapter qualifies for this interface.

For recovery, `WorkspaceRelease::restore` takes the owner's retained references and an exact tagged source. Resolve the host through `RegistryReaders` and borrow the provider's `PinnedReader` with its existing connection and URL checks. Read only by digest. Use the same verifier for CLI downloads and recovery. The CLI discovers candidate signatures. The controller checks only the retained signature, even if a different signer or a new referrers list is available. The restored distribution still needs a current placement and authority.

Serialize release creation for a deployment under the resource lock. Reuse an existing private release only for equal source, workload, configuration, spec, actor and reason. Route private activation through `Releases::activate_private`, bound to deployments. Check and update the pointer in the same transaction. An interrupted controller can report the same release again. Generic activation refuses a private candidate or a current private release.

For a first private container, the deployments plugin selects one configured installation by workspace, target and package repository. Derive the workload from the signed bundle. Pin the actor, resource generation, target configuration, installation and exclusive host in the plan digest. Store the request in `p_deployments.private_app_orders` in the same transaction as the deployment. Recheck the plan when cutting the release. Preserve the deployment queue, policy and approval gates. The private path never asks the ordinary image rollout to run this workload.

Run a `deployments.bundle` child while the pipeline is waiting at rollout. Let it bind its own identifier to that order. Accept the rendered decision only from the requesting account's current browser session. Keep the gateway's rights question separate. Reopen the release and the reviewed placement, then advance one recorded stage at a time under both program leases. Require fresh gateway confirmation for activation. The pipeline requires the matching child's receipt, an observed generation and a running resource on that release before completing.

The private install CLI uses the ordinary registry transport and the existing `resources.get` and `deployments.bundle` actions. The release identifies the source tag. The resource selects the target and generation. Send only these selections and immutable digests to One. Check that the returned selection and image agree with the verified bytes and that the server requires a browser. On confirmation, require an exact plan digest and a deployment ID. The CLI reports a request and leaves activation to the deployment controller.

Use the existing Deployment details page for `triggerDetail.private_app` placements and hide ordinary promotion for these releases. Return only the confirmation state to the requesting browser. Keep session IDs private. Re-read App permission requests through the versioned Approvals inbox. The decision carries the version, payload hash and package digest. Close both review contexts on workspace changes.

Make local creation available from the Apps header independently of catalogue contents and live updates. Assemble a shell command from a fixed set of templates, a single validated folder name and two switches. Use an explicit relative path to enter the new folder. Show the CLI's offline build prompt and check the bundled text against the source in package tests. Keep input in the dialog and discard it when the workspace changes or the dialog closes.

Route direct local installs and dry runs through the same authenticated comparison as updates. Only authenticated candidates with matching repository, publisher and expected App identity may explain their requests. Report missing host features before saving any new publisher approval or package. Recheck the App name inside the selection lock before pinning a new tag.

On the first interactive folder deployment, keep the existing resource ID option. Let the user request a new resource by selecting a visible App project and a healthy workspace target, optionally scoped to a named server group. Reuse the explicit folder placement and confirmation path. Do not select by list order or interpret non-interactive input as a destination.

## 1. Data model

Schema `p_app_document`, owned by plugin `app-document`. A document's text is kept only for apps without a repository; for the others One keeps commit, hash, issues and the compiled spec.

```sql
CREATE TABLE p_app_document.documents (           -- the last 200 per app
  resource_id TEXT NOT NULL, ref TEXT NOT NULL, commit_sha TEXT NOT NULL, path TEXT NOT NULL,      -- .works/works.yml | .works/apps/<name>.yml
  workspace_id TEXT NOT NULL, hash TEXT NOT NULL, spec_version INT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('in_force','superseded','errors','ignored')),
  issues JSONB NOT NULL DEFAULT '[]', read_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, ref, commit_sha, path));
CREATE UNIQUE INDEX documents_in_force ON p_app_document.documents (resource_id, ref) WHERE state = 'in_force';

CREATE TABLE p_app_document.inline (              -- apps without a repository; every version is kept
  resource_id TEXT NOT NULL, version INT NOT NULL, body TEXT NOT NULL, hash TEXT NOT NULL, author TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (resource_id, version));

CREATE TABLE p_app_document.drafts (
  id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, source JSONB NOT NULL, commit_sha TEXT,         -- the id of the H02 run
  made_by TEXT NOT NULL CHECK (made_by IN ('document','catalogue','rules','agent')), body TEXT NOT NULL,
  fields JSONB NOT NULL, fits JSONB NOT NULL, questions JSONB NOT NULL DEFAULT '[]',               -- fields: [{path, how: found|guessed, where, why}]
  state TEXT NOT NULL CHECK (state IN ('open','accepted','discarded')), pull_request TEXT, tries SMALLINT NOT NULL DEFAULT 0, created_at TIMESTAMPTZ NOT NULL DEFAULT now());

CREATE TABLE p_app_document.packages (
  workspace_id TEXT NOT NULL, digest TEXT NOT NULL, repository TEXT NOT NULL, form TEXT NOT NULL,
  document_hash TEXT NOT NULL, config JSONB NOT NULL, migrations JSONB NOT NULL DEFAULT '[]',      -- [{name, hash, mark}]
  signer TEXT, verified_at TIMESTAMPTZ, refused TEXT, build_id TEXT, size_bytes BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (workspace_id, digest));
CREATE TABLE p_app_document.cleared (resource_id TEXT NOT NULL, hash TEXT NOT NULL, reason TEXT NOT NULL, by TEXT NOT NULL, at TIMESTAMPTZ NOT NULL, PRIMARY KEY (resource_id, hash));
CREATE TABLE p_app_document.signers (
  workspace_id TEXT NOT NULL, kid TEXT NOT NULL, name TEXT NOT NULL, public_jwk JSONB NOT NULL, from_at TIMESTAMPTZ NOT NULL, until_at TIMESTAMPTZ,
  withdrawn_at TIMESTAMPTZ, added_by TEXT NOT NULL, PRIMARY KEY (workspace_id, kid));

CREATE TABLE p_app_document.stages (
  release_id TEXT NOT NULL, environment TEXT NOT NULL, stage TEXT NOT NULL, deployment_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('waiting','running','done','failed')), detail JSONB NOT NULL DEFAULT '{}', -- what was made, code of a failure, how to go on
  workspace_id TEXT NOT NULL, resource_id TEXT NOT NULL, identity_hash TEXT NOT NULL, operation_key TEXT NOT NULL,
  attempt BIGINT NOT NULL, observed TEXT, started_at TIMESTAMPTZ, ended_at TIMESTAMPTZ,
  PRIMARY KEY (release_id, environment, stage));
CREATE TABLE p_app_document.moves (
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, environment TEXT NOT NULL, from_target TEXT NOT NULL, to_target TEXT NOT NULL,   -- the id of the H02 run
  plan JSONB NOT NULL, step TEXT NOT NULL, read_only_at TIMESTAMPTZ, opened_at TIMESTAMPTZ, undo_until TIMESTAMPTZ, state TEXT NOT NULL);
```

`resources`, kind `app`: optional block `document { path, hash, form?, package?, needs[], settings[], features[], access, tools, smoke[] }`, filled only by the format `works-app`. No other table
changes. `ReleaseSource` gets `package: Option<String>` (serde default). `keep_digests` in `resources` today collects the images of `workload.processes` from the newest 50 releases of any result; it
also collects `source.package` and always adds the last 10 distinct live App releases. The package pin is a full registry reference with a SHA-256 digest. The current workload contract has no bundle field. When that field lands, include its package in the same query.

The resources plugin owns `p_resources.live_apps`. The current release, bounded activation history and release event change in the same transaction. On upgrade seed only a matching current App release. Serialize retention against switches, allow concurrent switches for different resources and keep the API listing and registry keep set consistent before and after pruning.

## 2. Contracts

### 2.1 `crates/app-document`

`Document`, `Issue`, `Rights`, `RightsDiff` and `compare_rights` are those of `ever-app-spec`; `CapabilityReport` and the comparison inside `check` those of `ever-app-capability`.
`read` (places), `patch` and `draft` are One's own.

```rust
pub fn read(text: &str, at: &RepoView) -> Read;                              // Read { document: Option<Document>, issues: Vec<Issue>, hash }
pub fn check(doc: &Document, target: &CapabilityReport, with: &CheckWith) -> Check;  // CheckWith { environment, package: Option<&PackageConfig>, others: &[CapabilityReport] }
pub struct Check { pub issues: Vec<Issue>, pub form: Option<AppForm>, pub needs: Vec<NeedChoice /* {name, engine, how: new|external|off} */>, pub fits: Vec<String> }
pub fn compare_rights(in_force: &Rights, wanted: &Rights) -> RightsDiff;     // { lines: Vec<RightLine { class: Added|Wider|Narrower|Removed|Same, kind, key, sentence, purpose }>, hash }
pub fn patch(text: &str, change: &Change) -> Result<String, PatchRefused>;   // Change { path, value: Option<Value>, was: Option<Value> }; refused: AliasedValue | OtherDataChanged | Moved
pub fn draft(tree: &RepoView, plan: &DetectPlan) -> Draft;                   // deterministic; crates/build-detect gives DetectPlan
pub struct Issue { pub code: Code, pub level: Level, pub path: String, pub line: u32, pub column: u32, pub message: String, pub fix: Option<Fix>, pub fits: Vec<String> }
pub trait RepoView { fn file(&self, path: &RepoPath) -> Option<&[u8]>; fn list(&self, dir: &RepoPath) -> Vec<RepoPath>; }  // nothing else is reachable
```

### 2.2 Codes

| Group | Codes |
|---|---|
| File | `file_too_large`, `out_of_range` (too many levels: with limit and depth), `duplicate_key`, `yaml_alias_limit`, `yaml_syntax`, `unknown_field`, `invalid_type`, `required`, `path_outside_repository`, `file_missing`, `duplicate_name`, `two_documents`, `owned_by_document`, `newer_version_not_effective`, `category_unknown` |
| Rules S1 §4 | `needs_spec_version_2` (V2-01), `form_forbids_field` (02), `sql_engine_unavailable` (03), `need_unavailable` (04), `public_route_too_wide` (05), `public_access_proposed` (06, warning), `purpose_missing` (07), `secret_in_document` (08), `reserved_name` (09), `rights_waiting` (10, info), `preview_rights_withheld` (11), `app_id_permanent` (12), `exactly_one_of` (13), `app_file_unclear` |
| Needs | `need_declared_twice`, `need_option_missing`, `sqlite_one_copy` |
| Target | `form_unavailable`, `sign_in_mode_unavailable`, `limit_above_target` (which limit, wanted, offered), `override_not_allowed`, `environment_wider_access`, `target_excluded` (the document says `supported: false`) |
| Package | `mark_left`, `mark_undeclared`, `mark_in_hashed_file`, `mark_value_unsafe`, `secret_found`, `link_outside`, `not_signed`, `signer_not_accepted`, `package_changed`, `migration_mark`, `licence_unknown` |
| Release | `migrations_ahead`, `waits_for_settings`, `release_open_to_all` (the call without a session got in), `test_person_refused`, `health_failed` |

**One set of names.** Where version 1 of the App spec already has a name for the same problem, that name is used: it is public and never renamed. The list lives in `spec/app-spec` of the shared packages. Where a rule of version 2 judges more than the one of version 1, both names stay, each in documents of its version: `reserved_name` and `reserved_env_name`, `sqlite_one_copy` and `volume_replicas`, `need_unavailable` and `dependency_unavailable`, `secret_in_document` and `literal_secret_value`, `licence_unknown` and `license_declared_mismatch`.
Package codes also: `package_unsafe` (S6 §1), `not_ascii`, `path_too_long`; `framework_too_old` and `smoke_method` in the group File;
`limit_above_target` also names `start time` and `memory`; `not reproducible` is a mark of a package, not an issue.

The codes and their messages live in `ever-app-spec`, those of packages in `ever-app-package`; *Release* and the codes of files beside the document are One's. A code is never reused.

### 2.3 `crates/app-package`

```rust
pub fn pack(result: &Path, doc: &Document, facts: &BuildFacts, cleared: &[Hash]) -> Result<Package, Vec<Issue>>;   // Package { config, parts, digest }
pub async fn push(session: &oci::Session, p: &Package, attached: &[Attached]) -> Result<Digest, OciError>;
pub async fn open(session: &oci::Session, digest: &Digest, accept: &Accept) -> Result<Opened, Vec<Issue>>;         // checks digest, signature, attached parts
pub fn fill(opened: &Opened, values: &BTreeMap<String, String>) -> Result<Filled, Vec<Issue>>;                     // Filled { parts as streams, hash }
pub enum Stage { Built, Checked, Planned, Approved, Created, Migrated, Uploaded, Verified, Live }
#[async_trait] pub trait StageHost: Send + Sync {                            // One's program, the desktop shell, the fake
    async fn done(&self, r: &Release, s: Stage) -> Result<Option<Facts>, StageError>;   // asks the target, never only our own notes
    async fn run(&self, r: &Release, s: Stage, key: &str) -> Result<Facts, StageError>; // StageError { code, what_exists, go_on: Retry | Settings | Person | Never }
}
pub async fn advance(host: &dyn StageHost, r: &Release) -> Advance;          // first stage that is not done; the order lives only here
```

The archive form, the configuration, the digest and the marks come from `ever-app-package` (spec decision 35). `PackageConfig` has no packer name; it stands in the provenance.

The independent release implementation lives in `ever_one_app_release::stages`. `Release::new` takes the authenticated distribution and host scope. `advance` rechecks earlier evidence and applies at most one stage, then the scheduler can persist the outcome. A host returns `None` only for confirmed absence. An inconclusive read must stop that attempt. On recovery, recreate the release from the same signed bytes and durable identity. Each host checks its current lease and authority before any effect.

The `AppStages` slot is reserved for the deployments plugin’s durable attempts. Only the App document plugin installs the journal. `advance_recorded` begins a new attempt before asking the host. A matching completion records only the independently observed digest. A failure records the category, safe diagnostic code and any remaining effect by digest. A missing acknowledgement leaves the attempt running. The next attempt checks the target before any write. Every attempt rechecks earlier observations, even after a previous live result. The host still needs the current H02 lease, permissions and fresh target evidence.

The private gateway records a publication fingerprint in the transaction that signs the policy. It covers the gateway, route, environment, program, package and envelope. Retain the receipt after withdrawal so a stale controller cannot publish it again. `Pending::confirmed` checks current authority on both sides of the observation. It returns the original version only after the current enrolled gateway reports its latest signed document. Verify the signature and all parts, the installation owner and the exact active App entry. A local closure applies from receipt of its signed change, including before the next policy.

The private container host in `ever_one_app_release::private` works with a bound `ObservedTarget`. The two adapters check for a matching upstream before a stage attempt. A source change invalidates the plan. A staged upload with pending readiness waits. Verification and promotion separately call the authenticated and anonymous gateway tests. The deployments controller entry is `PrivateApps::advance` and it requires a live step, the original reservation, the authenticated package, an independently rendered plan and the gateway publisher. It cannot infer operator consent from a journal entry. This profile requires a preinstalled gateway.

For the process test, build `ever-one` and run `cargo test -p ever-one-app-release --lib --no-run`. Supply that test executable as the second argument to `python3 scripts/test-app-stage-recovery.py /path/to/ever-one /path/to/ever_one_app_release-TEST`. The test signs a temporary App. Each target has 126 interruption points. The fake persists one file per observed effect and rejects a duplicate, even if its key matches. The test stops at call boundaries and makes no claim about a provider’s internal transactions.

### 2.4 Additive changes in existing contracts

- `ManifestFormat::declare_for(&self, doc: &Value, cx: &DeclareCx) -> Result<Declaration, Vec<Problem>>`, default `self.declare(doc)`; `DeclareCx { target_kind, report: Option<CapabilityReport>,
  environment }`.
- `build::Strategy::App` (`"app"`); the result of a build gets `package: Option<ImageRef>`. `Strategy::ALL` grows to 6; code that matches on it is updated with it.
- `VerifyPolicy` gets `keys: Vec<Value>` (public JWKs, serde default, empty: the workspace's key only).
- `deployments`: phase names may be stages; end state `waiting_settings`; action `deployments.continue`.

## 3. Programs and consumers (H02)

| Program | Group | Steps | On failure |
|---|---|---|---|
| `deployments.bundle` (child of `deployments.pipeline`, replaces `rollout` for a resource with `document`) | with the pipeline | `app-package::advance` from `created` to `live`, one step per stage | `abandon` on the target, stage marked, old release serves |
| `app-document.draft` | `app-draft:<workspace>:<repo>` Refuse | read tree → document, catalogue, rules → check against the targets → agent (phase 4) → store | draft with what is known |
| `app-document.move` | `resource-lifecycle:<res>` Queue | plan → install closed → first copy → old read-only → last copy → compare → test call → compare old → host → open → watch → pause old | old place opens again |

Consumers: `source.changed` → read, check, commit status, then H10's trigger runs only for a version in force; `resource.deleted` → rows closed, packages freed; settings changed (H09) → `continue` of
a release that waits for settings.

## 4. Per target

| Target | `created` | `migrated` | `uploaded`, `verified`, `live` |
|---|---|---|---|
| Edge cloud | the driver's `prepare` | its `migrate` | its `stage`, `AppProbe`, `activate` |
| Cluster | need resources ready | one job with the image | new ReplicaSet without traffic → test call → Service switch |
| Server | same | one-shot process on the node | new containers beside the old → test call → route switch |
| This computer | the desktop app's `StageHost` | shell | shell |

Servers and clusters use `apply`, `observe` and `run` that exist today; the split in stages is in `deployments.bundle`. The test call on them goes to the new copies through the same `AppProbe`
(H67), or, while an app has no gateway, to the health path only, and the release says "tested without the gateway".

## 5. Frontend (`packages/plugins/app-document`)

*Document*: text editor with issues and a form; both send the same change. *Setup*: features as cards with numbered steps. *Releases*: nine stages with text states, "Continue", what exists. *Move*:
plan, progress, undo. *Signers* in the workspace's settings. One chunk per page; data by REST, live by `app-document:<workspace>`.

## 6. Tests

- **Fixtures:** the vectors of the shared crates (`fixtures/S1`, `fixtures/S6`) through our reader and packer; the results as JSON are compared with those of the TypeScript form.
- **Property:** patches on generated documents (A-H68-14); `pack` on shuffled trees (A-H68-18); `advance` with a stop at every call (A-H68-24).
- **Fuzz:** reader and package opener, 10 minutes a night; no panic, no use of memory above 256 MB.
- **Integration** on real PostgreSQL: version in force under two pushes at once, requests that replace each other, signers, `keep_set`, waiting for settings.
- **Conformance:** `StageHost` suite for the fake, `target-node`, the cluster, `target-edge` with its fake.
- **E2E:** connect a repository, fix an issue with one click, fill in settings, continue, go back; keyboard and screen reader.
- **Speed:** read and check under 50 ms for 256 KiB; pack 20,000 files under 20 s; the plan for 10 needs under 1 s without the target's share.

## 7. Phases

1. Reader, rules, check for container form, format `works-app`, settings: "an app described by `.works` deploys on today's targets". **Needs `ever-app-spec` and `ever-app-capability`.**
2. Writer and package. **Gate:** both readers agree, comments are kept, and two machines give one digest.
3. Stages on all targets, edge form. **The edge form needs the contract of the edge cloud target**, which a later spec defines.
4. Agent drafts, moves.
