# Plan H68: App document and release

**Spec:** [spec.md](./spec.md). Ids are `<prefix>_<ULID>`; this spec adds no new prefix: a release is `rel_`, a deployment and a build keep theirs, a package is its digest. Times are UTC.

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
  state TEXT NOT NULL CHECK (state IN ('waiting','running','done','failed','skipped')), detail JSONB NOT NULL DEFAULT '{}', -- what was made, code of a failure, how to go on
  started_at TIMESTAMPTZ, ended_at TIMESTAMPTZ, PRIMARY KEY (release_id, environment, stage));
CREATE TABLE p_app_document.moves (
  id TEXT PRIMARY KEY, resource_id TEXT NOT NULL, environment TEXT NOT NULL, from_target TEXT NOT NULL, to_target TEXT NOT NULL,   -- the id of the H02 run
  plan JSONB NOT NULL, step TEXT NOT NULL, read_only_at TIMESTAMPTZ, opened_at TIMESTAMPTZ, undo_until TIMESTAMPTZ, state TEXT NOT NULL);
```

`resources`, kind `app`: optional block `document { path, hash, form?, package?, needs[], settings[], features[], access, tools, smoke[] }`, filled only by the format `works-app`. No other table
changes. `ReleaseSource` gets `package: Option<String>` (serde default). `keep_digests` in `resources` today collects the images of `workload.processes` from the newest 50 releases of any result; it
also collects `workload.bundle.package` and `source.package`, and always adds the last 10 releases that were live, so a run of failed releases cannot push them out.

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
| Package | `mark_left`, `mark_undeclared`, `mark_in_hashed_file`, `mark_value_unsafe`, `mark_unsafe_place` (S6 §2.3, T20), `secret_found`, `link_outside`, `not_signed`, `signer_not_accepted`, `package_changed`, `migration_mark`, `licence_unknown` |
| Release | `migrations_ahead`, `waits_for_settings`, `release_open_to_all` (the call without a session got in), `test_person_refused`, `health_failed` |
| Packer | `package_too_large` (which limit of decision 38, how much, at most), One's |

**One set of names.** Where version 1 of the App spec already has a name for the same problem, that name is used: it is public and never renamed. The list lives in `spec/app-spec` of the shared packages. Where a rule of version 2 judges more than the one of version 1, both names stay, each in documents of its version: `reserved_name` and `reserved_env_name`, `sqlite_one_copy` and `volume_replicas`, `need_unavailable` and `dependency_unavailable`, `secret_in_document` and `literal_secret_value`, `licence_unknown` and `license_declared_mismatch`.
Package codes also: `package_unsafe` (S6 §1), `not_ascii`, `path_too_long`; `framework_too_old` and `smoke_method` in the group File;
`limit_above_target` also names `start time` and `memory`; `not reproducible` is a mark of a package, not an issue.

The codes and their messages live in `ever-app-spec`, those of packages in `ever-app-package`; *Release* and the codes of files beside the document are One's. A code is never reused.

### 2.3 `crates/app-package`

```rust
pub fn pack(result: &Path, doc: &Document, facts: &BuildFacts, cleared: &[Hash]) -> Result<Package, Vec<Issue>>;   // Package { config, parts, digest }
pub async fn push(session: &oci::Session, p: &Package, attached: &[Attached]) -> Result<Digest, OciError>;
pub async fn open(session: &oci::Session, digest: &Digest, accept: &Accept) -> Result<Opened, Vec<Issue>>;         // checks digest, signature, attached parts
pub fn check_marks(files: &[MarkedFile], marks: &[PackageMark]) -> Vec<Issue>;                                     // S6 §2.3, run by pack
pub fn fill(files: &[MarkedFile], marks: &[PackageMark], values: &BTreeMap<String, String>) -> Result<Filled, Vec<Issue>>; // Filled { changed files, digest }; over Opened with T21
pub enum Stage { Built, Checked, Planned, Approved, Created, Migrated, Uploaded, Verified, Live }
#[async_trait] pub trait StageHost: Send + Sync {                            // One's program, the desktop shell, the fake
    async fn done(&self, r: &Release, s: Stage) -> Result<Option<Facts>, StageError>;   // asks the target, never only our own notes
    async fn run(&self, r: &Release, s: Stage, key: &str) -> Result<Facts, StageError>; // StageError { code, what_exists, go_on: Retry | Settings | Person | Never }
}
pub async fn advance(host: &dyn StageHost, r: &Release) -> Advance;          // first stage that is not done; the order lives only here
```

The archive form, the configuration, the digest and the marks come from `ever-app-package` (spec decision 35). `PackageConfig` has no packer name; it stands in the provenance.

**Where a file stands in a package** (T18). Every name is relative to the folder of its part and written with `/` on every system: the worker part holds the files below the folder of `worker.entry`, so the entry stands as the file name of `worker.entry` (`dist/server/index.js` is `index.js` in the archive); the static files part holds those below `worker.assets.dir` or `static.dir`; a migration is `<need>/<path below migrations.dir>`, and a file that `migrations.contract` names (by its path in the repository or below the folder) is `contract`. A folder of one part that lies below another's is packed once, in its own part. Two parts in the same folder would be packed twice, the worker's code as static files for anyone to read, so the layout is refused at the second one (`package_unsafe`, `path_twice`, at its path in the document). The vectors of `ever-app-package` reach their digests only with this layout, so a packer that matches them cannot place a file elsewhere. `pack` takes the document's bytes and reads them with One's reader first (a document with errors is never packed); `pack_layout` packs a layout already read. A file that cannot be read is `PackError::Read`, apart from the issues.

**What the packer keeps out** (T19, decision 37). By name, never cleared: `.env*` (`secret_found`, reason `env_file`), `id_rsa`, `id_dsa`, `id_ecdsa`, `id_ed25519` and `*.key`, `*.p12`, `*.pfx`, `*.jks`, `*.keystore` (`secret_found`, `key_file`). What version control keeps (`.git`, `.hg`, `.svn`, `.bzr`, the folder or the file a submodule leaves) is left out without an issue, so a part whose folder is a checkout still packs; the result lists each such path with its kind (`Package::left_out`, `version_control`) for the build log. A link to a file inside its part's folder is packed as a copy under the link's name; a link to a folder is not followed (`package_unsafe`, `not_a_file`); a link out of the folder, into what the part leaves out (version control's files, another part's folder), or to nothing, is `link_outside`, and one to a file that its name keeps out is `secret_found` as the file is; where a link leads is its fully resolved path (every further link and `..`), held against the part's folder resolved the same way. Every UTF-8 file is then scanned line by line: a PEM private key block (`private_key`; its value is the block alone, from `-----BEGIN` to the end of its `-----END …-----`, and the other rules read its lines too, since a bundle may be one line), what `secrets::redact::scrub_key_shapes` would hide (`key_shape`: a known prefix and its token, the platform's keys, an access key id, a JSON Web Token), a URL with a password (`url_password`), and a value given to a name `secrets::looks::secret_name` accepts that `secret_value` flags (`secret_value`; the only place a high-entropy string counts, so minified code does not raise alarms). The name may be written in camel case (`secretAccessKey`, read as `secret_Access_Key`) or be a header's `Authorization`, whose scheme is no part of the value; the value may follow `=`, `:` or, quoted, `||` and `??`; and both may stand in a text inside a text, where `\"` is the quote and `\n` no part of the name. A bare value is read for its first 256 bytes. A file that is not UTF-8 is read as UTF-16 when its byte order mark or zero bytes say so, otherwise as UTF-8 with what is not replaced, its first 16 MiB only, for the private key, key shape and URL rules; a value under a secret's name counts only in UTF-8 text. Each alarm is `secret_found` with its file, line and `sha256:` of the value, and never the value. An alarm whose digest the person cleared does not stop the build: the clearing is written into the configuration as given, and `Package::cleared` lists those alarms with their places for the plan. After the shared writer has set each migration's phase, an `expand` one whose SQL drops, truncates, renames, changes a type, adds a constraint or a unique index, sets `NOT NULL`, or adds a `NOT NULL` column without a default of its own (each change of an `ALTER TABLE` is read by itself) is `migration_mark` at the line of that statement. The SQL reader skips comments, quoted names and strings (a backslash escapes only in `E'…'`), and dollar-quoted bodies.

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
