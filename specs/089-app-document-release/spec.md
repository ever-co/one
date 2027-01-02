# Spec H68: App document and release — one file describes an app, one package runs for everybody, one order of steps brings it live

**Contracts:** [S1, the App document](contracts/S1-app-spec.md) and [S6, the App package](contracts/S6-app-package.md), with
[S2, the gateway protocol](../088-app-gateway/contracts/S2-gateway-protocol.md). Where this spec and a contract differ, the contract counts.

**Parents:** [H01](../022-resource-model/spec.md), [H02](../023-durable-programs/spec.md), [H09](../030-config-secrets/spec.md),
[H10](../031-releases-deployments/spec.md), [H11](../032-builds-registry/spec.md), [H22](../043-service-catalog/spec.md),
[H48](../069-developer-experience/spec.md), [H67](../088-app-gateway/spec.md). The edge cloud target, tools and approvals for apps, the desktop
app and sessions in which apps are built are described by later specs, named here by what they do.

---

## 1. What this adds

Today an app is described to Ever One by `ever-app.json`, a Compose file or a form, and a release is a set of container images. H68 adds the App document `.works/works.yml` (S1) as
one more way to describe an app, the **package** (S6) as one more thing a release can hold, and the order of steps that brings it live on every kind of target.

| Piece | Where |
|---|---|
| **Rules, report comparison, packer**: the pieces that must be equal in both products | shared crates of `ever-co/primitives` (decision 2) |
| **Reader with places, writer, drafts** of an App document, as a library without database or network | new crate `crates/app-document` over them |
| **Package**: scan, signature, registry, and the **stages of a release** as a library | new crate `crates/app-package` over them |
| **Plugin `app-document`** (schema `p_app_document`): which version of a document is in force, issues, drafts, signers, stages of each release, moves | new plugin `crates/plugins/app-document` |
| **Manifest format `works-app`** beside `ever-app` and Compose | the plugin, through the slot `ManifestFormats` |
| **Build strategy `app`** and the child program **`deployments.bundle`** | `builds` (H11), `deployments` (H10), additive |
| **Commands** for an author's own pipeline | `ever-one app check\|draft\|pack\|publish\|verify` |

## 2. User scenarios

1. **Deploy what the file says (P1).** A repository has `.works/works.yml` with a web container and a PostgreSQL need. The person connects it, sees what will be made, and the app
   runs on a server. *Test:* the S1 fixture `container-postgres` on `target-node`.
2. **A mistake in the file (P1).** A push has an unknown key. The running app stays as it is. The person sees the line, the code `unknown_field`, "did you mean `publicRoutes`?", and
   the last good version that is in force.
3. **It does not fit (P1).** The app needs `postgres`; the chosen cloud account has only `sqlite`. The check says so before anything is made, and names the server of the same
   workspace that fits.
4. **The app asks for more (P1).** A commit adds a public route. The new code goes live with the old rights, and one request waits for a person.
5. **A setting is missing (P1).** A required key was not given. The app is closed. An admin who opens it sees what is missing and where to enter it; a program gets a code; agents
   do not see its tools.
6. **No file in the repository (P1 by rules, P3 with an agent).** One proposes a document and says what it found, what it guessed and which targets fit.
7. **Change a value on the screen (P2).** The app's memory is raised in the console. The commit changes one line; comments stay.
8. **Publish from my own pipeline (P1).** An author runs `ever-one app pack` and `publish` in CI, without an account at One. A forgotten `.env` stops it.
9. **Install a signed app (P2).** The package is refused when its bytes changed, or when its signer is not accepted by the workspace.
10. **A step breaks (P1).** The upload fails. The old release serves. "Continue" goes on at the upload, not at the beginning.
11. **Move an app (P3).** An app moves from the cloud account to an own server with its data, with minutes in which it can only be read, and back again.
12. **An interface with its API elsewhere (P1).** The Ever Teams web interface is deployed alone; its API runs in a container at another address.

## 3. Decisions

### 3.1 The document

1. **One format** (S1). `.works/works.yml` with `kind: app` and `.works/apps/<name>.yml` for more apps. H68 invents no field. A file with another `kind` is not ours: it is left
   alone and the next format is tried.
2. **Same meaning in both products**. What must be equal is written once in `ever-co/primitives` (public, a Rust crate and a TypeScript package per piece, the same
   vectors): **`ever-app-spec`** (types, schema, rules and codes of S1, precedence, comparison of rights), **`ever-app-capability`** (the report of S1 §6 and the
   comparison of a document with it) and **`ever-app-package`** (writer, opener, marks and digest of S6). One pins their versions and writes none of it again. The S1 and S6 fixtures
   are their vectors; our CI runs them through our own reader and packer too.
3. **Reader.** Built on `ever_one_yaml` events, so each value has a line and a column. Limits of S1 §1 (256 KiB, depth 12, 100 aliases) are checked by the reader itself, because
   the YAML crate allows more. At most 200 issues are reported. No code of the repository is run, no address is fetched, no file outside the repository is read; a path with `..`,
   an absolute path or a link that leaves the repository is the issue `path_outside_repository`. The YAML step is the one of S1 §1, with its vectors
   in `ever-co/primitives` (`spec/app-spec/vectors/yaml.json`). For version 2 documents the refusal of every anchor in `ever_one_yaml::load` gives way to
   `Aliases::Bounded` with S1's count: at most 100 alias nodes, which make at most 10,000 nodes.
4. **An issue** has a code, a level (`error`, `warning`, `info`), the path in the document, line and column, one sentence, and a fix when there is one: a text change that can be
   applied with one click. Codes are words in snake case, the same in both products, and never change their meaning; the rule number of S1 §4 stands beside them. The list
   is in plan §2.2. Order: errors first, then line, then code, so two readers can be compared.
5. **Older and newer versions**. Version 1 documents are read as they are. Version 2 blocks in a version 1 document are `needs_spec_version_2` with the one-line fix. A
   document of a newer version than we know is read and its known part is checked, but it never comes into force by itself (`newer_version_not_effective`), because a block we do
   not know may be about access. The app runs on with its last version; a person with `app-document:write` may accept the new one after seeing the list of what is not understood.
6. **Which version is in force**. Each push to the connected branch is read. The last version without errors is in force. A push with errors changes nothing, gives a
   commit status and a notice, and the app page shows both commits. A change that touches only the document still makes a release. In force means what runs: the
   document of the commit the running release was built from, set as `deployments` moves its release pointer (`deployment.released`, in that order). A rollback brings
   the older commit's document back, and a release of a commit with no document leaves none in force. The gate only checks: a deploy that names a commit asks it as a
   push does, and a commit with errors is refused with the first error's code and place.
7. **Other files beside it.** `.works/works.yml` wins over `ever-app.json`, and both win over Compose. When two describe an app, the warning `two_documents` names the one that
   is used. `ever.yml` (H48) describes a workspace; it may point at an App document (`document: .works/works.yml`), and then a field that the document owns is refused there with
   `owned_by_document`.
8. **Published schema and help in the editor**. One serves the schema at `/v1/app-document/schema/2.json`; `ever-one app init` writes the comment line that editors read.
   The console's editor calls the same check while typing, and shows the issues at the line.

### 3.2 What each block becomes

9. **The app**. Title, summary, categories and icon fill the app's page. The id is One's own permanent resource id; name and host may change (S1 V2-12). The icon must be
   a PNG of at most 1 MB; it is re-encoded before it is shown.
10. **One resource per document.** `works-app` declares one `app` resource. Its spec keeps the document's hash and the parts One acts on, in the new block `document`. The kind
    `app` gets that block as an additive change; without it nothing changes.
11. **Runtime**. `container` compiles to processes, as `ever-app` does today. `worker` and `static` compile to `Workload.bundle`, which the edge cloud target runs. `alternatives[]`: the first form
    that the target's report names is used, and the release records it. On servers and clusters `worker` is refused until H43 as amended ships it; the issue names the targets that
    fit.
12. **Helper services**. `components[]` without a route run beside the app, in its own private network, with no address outside and no gateway entry. They share the app's
    life: release, pause, removal. The target's report lists the forms beside which they can run (S1 §6 `helpers`): here `container` only. How each kind keeps them to
    their app is in §10: on a cluster a policy of the app's own (H07), on a server a network of the app's own, which the app's needs join too (H05).
13. **Commands**. `build` gives install, build and start commands, or `auto`. `auto` uses `build-detect`, which never runs the project's code to look at it. The dev
    command is for working on the app and never used in a release.
14. **Settings and secrets**. `env[]` becomes H09 settings of the app: each with its reason, the first link in the description as "where to get it", default, pattern,
    generator (H09 decision 14) or the content of a file the person uploads (at most 64 KiB, text). A generated value is made once and kept over releases. A value that looks like a
    key in the document is `secret_in_document`, and the value is never repeated in the issue.
15. **Optional features**. Settings with the same `prompt.group`, and needs, connections and model classes with the same `group` (S1 §3.6), are one feature: one switch,
    numbered steps in the order of the document, and "ready" when every required value of the group is there. Optional entries without a group are items of their own in the same
    list. A feature that is not ready is off; the app learns it because the values are not there.
16. **Reasons**. Each connection, model class, native ability and outside host is shown with the app's own words, marked as the app's words, next to our own sentence
    about what the right allows. A missing reason is the error `purpose_missing`.
17. **Who may open it**. The document proposes; the first deploy is `members` (S1 V2-06) or narrower. After the first install the setting belongs to the app's admins; a
    later commit can only raise a request.
18. **Overrides** follow S1 §3.7. The app page shows for each value where it comes from: person, environment, target or document. A person's value that is equal to the
    document's is still the person's.

### 3.3 Needs on own targets

19. **One table for all targets.** The edge cloud target maps needs to the services of its provider. On servers and clusters they become existing resources, made with the app, named by the need and owned by it:

    | Need | On a server or cluster | When it does not fit |
    |---|---|---|
    | `sql` `postgres`, `mysql` | database resource (H14) | an extension the engine lacks: `need_option_missing` |
    | `sql` `sqlite` | one file on a volume of the app; one copy of the process; backed up by H15 as a file | more than one replica: `sqlite_one_copy` |
    | `files` | bucket in the workspace's object storage (H34), key for this bucket only | no object storage: the issue names H34's setup |
    | `cache`; `keyValue` `strong` | cache database (H14); `strong` with writing to disk on | — |
    | `keyValue` `eventual`, `queue`, `vectors` | stores of H44 under the names of S1 §3.2 | until H44 ships: `need_unavailable` |
    | `browser` | not offered in this version | `need_unavailable` |
    | `state`, `steps`, `images`, `metrics` | not offered | `need_unavailable`, with the targets that have it |
    | `outbound` | egress rule (H30) where the target enforces it | shown as "not enforced here" |

20. **Engines in order**. The first engine of `engines[]` that the report offers is taken and fixed for the life of the need. Another engine later is a new need; its data
    does not move by itself. `external: allowed` offers "use my own" in the same place.
21. **The short form** `dependencies` is read as needs. A thing said twice is `need_declared_twice`.
    **A need of type `app`** (S1 §3.2, rules there) is one choice on the install page: an installed app of the workspace or a typed `https` address without a path. The
    chosen app is kept by id, so a new address of it makes a change of settings and a plan for each app that points at it. The stage `verified` asks `health` once
    from the place where the app runs; no answer stops with `needed_app_unreachable` and the other app's name. A removal lists the apps that point at it and goes on.

### 3.4 The check, the comparison and the plan

22. **The check** takes a document, a capability report (S1 §6), a package when there is one, and the environment. It gives issues, the form chosen, the engine of each
    need, and what the target cannot do. It is a pure function in `app-document`: the same input gives the same bytes. The plan screen of an edge cloud shows it; the desktop app and the author's command call
    the same function.
23. **When it runs:** while a person looks, on each push, before each plan, and again when a plan is approved. An error stops before anything is made. A report older than 24 hours
    is made new first.
24. **It names another place.** For each error about a target, the check tries the other targets of the workspace and names the ones that fit.
25. **The comparison of rights** (`ever-app-spec`) has two inputs: the rights in force and the new document. It covers who may open the app, public and `tokenOnly` routes, foreign origins
    and framing, scopes, abilities, hosts, model classes and tools. It gives `added`, `wider`, `narrower`, `removed`, `same`, each with a sentence, and a hash of the list; order and
    words are fixed. Only `added` and `wider` need a person (S1 V2-10): the release goes live with the old rights, and one request of kind **`app.rights`** waits. **One exception: the way of sign-in.** Without it nobody gets into the new version, so a release whose `signIn.mode` changes to one that waits for a yes is built and checked but not made live (`sign_in_waits`); the version that runs stays until a person answers. After a no the next version that asks for the old mode, or for `identity`, goes live as usual. H68 registers that
    kind at the approval record and raises the request; the yes is bound to the hash, and H67 publishes a wider value only with it. A newer push replaces it. A preview and a
    review can be added to the request as facts.
26. **What One adds to a plan** on servers and clusters: the same plan screen, with the resources of decision 19, the rights, and who can open it. A change that makes nothing new,
    opens nothing and loses nothing needs no approval, as today.

### 3.5 Writing

27. **A change on the screen is a small change of text.** `app-document.update` takes a path and a value. The writer finds the node by its place in the text and replaces only that, also inside lists and for block texts;
    a new key goes after the last one of its block with the same indentation; a key taken out goes with its lines and the comment above it, and one beside the dash of its list item leaves its
    place to what follows; quotes stay as they were. Everything else stays byte for byte, comments and `x-` keys included.
28. **It proves itself.** After the patch the text is read again. If anything but the asked value differs, nothing is written and the person gets the change as text to apply by
    hand. A value that comes from an alias is refused with `aliased_value`, because the change would reach other places. `yaml-rust2` gives an event's start only, and its
    `Marker::index` counts characters, though its documentation says bytes: `patch` finds a node's end itself and works in bytes. Its test list is the patch vectors of
    `ever-co/primitives` (`spec/app-spec/vectors/patch.json`: 234 cases and the refusal `aliased_value`). A change that adds an error to the document is refused with that error, and
    nothing is written; one that was there before holds no other change up. A value that looks like a secret is such an error in a setting; elsewhere it is written, and the answer's `warnings` name its place, never the value.
29. **Into Git, safely.** The change is one commit in the person's name through H08, on the connected branch, or as a pull request when the branch is protected or the workspace
    asks for it. It names the version it was based on, by the commit's full id and never by a branch; when the file changed meanwhile, the patch is made again on the new text; when
    the same value changed, or another item of a list stands at its place, the person chooses. Nothing is ever pushed by force. A pull request's branch is a new one: when an earlier
    change left a branch of its name, the next free name is taken, up to ten, and then the person is asked to merge or delete them. An app without a repository keeps its document in
    One, with the same writer and its history; its versions are deleted when the app is purged.

### 3.6 A repository without a document

30. **Order** (S1 §7). Valid document, entry of the catalogue for that repository, rules (framework, Dockerfile, Compose file, `ever-app.json`, the cloud's own
    configuration file), then an agent. The rules are `crates/build-detect` plus a writer for the App document.
31. **The cloud's configuration file is a hint.** Names of needs, entry, date and folder are read from it. Account numbers, ids and secrets in it are not copied, and the draft
    says so.
32. **The answer is honest.** For every field: found (with the file and line) or guessed (with the reason); the targets that fit; and what nobody can know from the code, as
    questions with a default. Nothing is deployed from a draft until a person accepted it. Accepting writes the file by a pull request, or keeps it in One.
33. **With an agent (P3).** When the rules find no start command, or the first build fails, an agent may propose. It works in a sandbox (H45) with the repository and
    the log, may change only `.works/**`, tries at most 3 builds, and ends with a pull request. Text in the repository is data, not an order to it. It is off until the workspace
    has a model and turned it on.

### 3.7 The package

34. **Made by the build**. Strategy `app` runs the document's commands in the sandbox that H11 already uses, on the person's node, in a sandbox or in CI, never
    on a shared cluster of the installation, and then packs. Form `container` is built by today's strategies; its package holds the document and the image's digest.
35. **Same input, same digest** (S6 §1): archives are `ustar` without compression, entries sorted by the bytes of their path, time zero, owner zero, mode 0644, JSON with sorted
    keys. No compression library takes part, so the Rust and the TypeScript form of `ever-app-package` reach the digest written in its vectors. It costs some space in the registry,
    not at the target. The packer's name and version stand in the provenance, not in the configuration, because the configuration is part of the digest. A file's name in a
    package is relative to the folder of its part, with `/`: the worker's files below the folder of `worker.entry` (the entry stands as its file name), the static files below
    their `dir`, a migration as `<need>/<path below migrations.dir>`; the shared vectors' digests hold only so.
36. **One package per form.** When `alternatives[]` gives more forms, the build makes one package each and an OCI index over them. A release names the one package it runs.
37. **Never in a package**: `.env*`, private keys, version control folders, dependency folders outside the build result, files outside the declared folders, links that
    leave them, files that the scan of `secrets::looks` marks. A person clears a false alarm by its hash and a reason, in the console or with `pack --clear <hash>`; it is written
    into the configuration (S6 §2) and shown in the plan. The scan takes the shapes the redaction hides and `looks`' URL and named-value rules, a name and its value in the forms a build writes them
    (`accessToken:"…"`, a source map's `\"`, a default after `||`); the hash is `sha256:` of the value. A link to a file inside its part's folder is packed as a copy, and judged as that
    file is; a link to a folder is not followed. Version control folders are left out without an issue, and the pack's result lists them.
38. **Limits of the packer:** 64 MiB of code, 100,000 static files, 2 GiB in all, checked on the sizes before a byte is read (`package_too_large`). The target's own limits come
    from its report and are checked by decision 22; start time and memory by decision 63. Files filled at an installation (decision 40) keep to the packer's limits too, checked
    before one is written.
39. **Attached:** parts list, licence notices of every bundled library, provenance (source commit, builder, strategy, packer, run), signature. A library without a known licence is
    a warning; the licence class of the app follows S6 §5. The tools part of S6 §1 is made by a builder of its own, which the packer calls; until that ships, a document with `tools` packs
    without that part and the plan says that its tools are not offered.
40. **Public values**. A page reads `/.ever/app.json`. Where a value must stand inside a file, marks `@@EVER:<NAME>@@` with a declared file and context are filled at
    `uploaded`, in memory, encoded for the context. A mark that is left, undeclared, or in a file whose name or integrity value has its hash, stops the build; the installer looks
    again after filling and refuses the release. At most 200 such issues are told at once. The hash of the filled bytes goes to the ledger. Where a mark may stand for its context, and how a value is encoded: S6 §2.3.
41. **Signed and checked**. The product's builder signs with the workspace's key (H11 decision 31). An author signs with their own P-256 key, made by `ever-one app
    keygen`. A workspace accepts its own key, our builder and the signers an owner listed (name, public key, from when, until when). The signature is checked at `checked` and again
    before `created`. Unsigned packages run only on this computer in development (S6 §1). A signer that is withdrawn stops new releases; what runs, runs on, with a notice.
42. **From the author's own pipeline**. `pack`, `check`, `verify` and `publish` need no account at One and talk only to the registry the author names. The exit code and a
    JSON report make them usable in any CI. The catalogue entry is H22's.

### 3.8 The stages of a release

43. **One order on every target** (S6 §3): `built`, `checked`, `planned`, `approved`, `created`, `migrated`, `uploaded`, `verified`, `live`. The stages are a library in
    `app-package`, with a small interface for "do this step, tell me if it was already done". One runs it in an H02 program; the desktop app runs it in its shell.
44. **On top of H10, not beside it.** `deployments.pipeline` stays the only pipeline. For a resource with a `document` block its steps are the stages:

    | Stage | Step of H10 | Edge cloud | Server, cluster |
    |---|---|---|---|
    | `built` | `build`, `release` | package | package and image |
    | `checked`, `planned`, `approved` | `artefacts`, `approve` | the plan `pln_` of the edge cloud target | the same plan screen |
    | `created` | `rollout` → `deployments.bundle` | `prepare` | need resources are there and ready |
    | `migrated` | same | `migrate` | job (cluster), one-shot process (server) |
    | `uploaded` | same | `stage` | new copies started, no traffic |
    | `verified` | same | test call through the gateway | health, then the same test call |
    | `live` | `verify`, `finish` | `activate` | switch of traffic |

45. **A failure before `live`** leaves the old release serving. The page says which stage failed, what exists now, what it costs while it waits, and how to go on. "Continue" starts
    at the first stage that is not done for this digest. Every stage asks "is it there already?" before it acts.
46. **Two releases at once.** The next one waits in H10's queue. A release that stopped half way does not hold the queue. A new digest may then start if its migrations begin with
    the list that was applied; otherwise `migrations_ahead` says which commit to build on.
47. **Migrations** follow S6 §3: each is `expand` or `contract`, read from the first line of the file or from `migrations.contract` of the need (S1 §3.2), and the packer reads the SQL for
    statements that remove, rename or tighten and refuses a wrong mark (`migration_mark`). On servers and clusters a migration command of the app is allowed instead of files; then its
    mark is `commandPhase`, the author's word, and the plan says so. Before `contract`, H15 makes an export and proves it.
48. **Verified** means: the health path answers, the document's smoke calls answer, one call as the test identity through the gateway (`AppProbe`, H67) gets in, and one call without a session, to a
    path that is not public, is turned away. The last one is the proof that nothing is open by mistake; it is left out, and the release says so, when a person opened the whole app
    to everybody.
49. **Required settings**. When one is missing, the release waits before `verified` with the state "waits for settings", which is no failure; on servers and clusters the
    new copies are not started. If an older release serves, it goes on serving. If not, the gateway answers `app_not_ready`: people who may set it up see
    the list and a link to One, others see "not ready yet", programs get the code, and the app's tools are not listed. Values are entered in One only. The last value given
    continues the release by itself.
50. **Going back** is H10's rollback under the rule of S6 §3. The check says for each older release whether it is possible, and why not. **The last 10 live
    releases** of each environment are kept with package, document, settings versions and list of migrations; packages they name are never cleaned up by the registry.
51. **Every release ends with two sentences:** who can open the app, and what is on the internet.

### 3.9 Moving an app

52. **Any target to any target**: edge cloud, cluster, server, this computer. A move is a plan first: the check against the new target, the form it will use, and for each
    need "moves", "starts empty" or "stays outside".
53. **What moves.** Data moves between needs of the same type and the same engine: `sql`, `files`, `keyValue`. A queue is emptied before the switch. `state` and `vectors` do not
    move; the plan says "the app must fill it again", and needs a word of acceptance. Another engine is a new install with the app's own export and import.
54. **Order.** Install at the new place, closed → first copy while the old one serves → old place read-only (`mode: readOnly`, S2 §5: people can read, other requests get
    `app_read_only`; schedules, queue delivery, events, writing tools and processes without a route stop) → last copy of what changed → compare counts and hashes, the old place once
    more right before the switch, because a reading request may write too → test call → switch the host → open. A difference repeats the last copy once, then the move stops. The
    read-only time is planned from the first copy and shown before. If it takes more than twice as long, the move stops and the old place opens again.
55. **After it.** Settings, secrets and rights stay the same, because they belong to One. People sign in again when the gateway changes. The old place is paused at once and removed
    after 14 days (S6 §3). Until the first write at the new place the move can be undone with one click; later, going back is a move of its own.
56. **To or from this computer** the same parts travel as one folder: package, document, data parts of H15 and the ledger's list, encrypted with a password the person sets. Secrets
    are in it only when the person says so.

### 3.10 Rights, audit, measures, limits

57. **Rights:** `app-document:read` (viewer), `:check` and `:draft` (developer), `:write` (developer; a commit also needs the right to the repository), `:publish` (developer, CI
    tokens), `:sign_trust` (admin), `:move` (admin). Approving stays `edge-cloud:deploy` or H10's approval. An assistant may read, check, draft and propose; it cannot accept a
    draft, a signer, a loss of data or a wider right.
58. **Audit:** document in force changed (commit, hash), draft accepted, value written (path, never the value; for a document kept in One together with its version), signer
    added or withdrawn, scan alarm cleared, package refused (reason), stage failed, release live, move started and ended. **Measured:** time per stage, check time, failed
    stages by code, documents with errors, drafts accepted and how many fields were changed after it, size of packages. No content of a document leaves the installation.
59. **Switched off** by feature `app-document.enabled`: the format is not registered, the actions are gone, existing apps run on with the version in force, and releases of them
    answer `feature_off`. `app-document.agent_drafts` and `app-document.moves` are separate switches, off by default until phase 4.
60. **Speed and size.** Reading and checking a document of 256 KiB takes under 50 ms. A workspace may read 60 documents a minute; more wait. Documents and issues of the last 200
    commits are kept per app.

### 3.11 Surfaces (constitution IX)

61. Every action of §5 exists in REST, CLI, MCP, the assistant and the console, with the same words for issues everywhere. Commit status and pull request comment use H62's.

### 3.12 Where the decisions are proven

62. Decisions and their criteria:

    | Decisions | Criteria |
    |---|---|
    | 1, 2, 3, 8 | A-H68-1, A-H68-2, A-H68-3 |
    | 4, 5 | A-H68-3, A-H68-4 |
    | 6 | A-H68-5 |
    | 9, 11, 12, 13 | A-H68-6, A-H68-7 |
    | 14, 15, 16 | A-H68-8, A-H68-9 |
    | 17, 18 | A-H68-10, A-H68-11 |
    | 20, 22, 24 | A-H68-12, A-H68-13 |
    | 30 to 33 | A-H68-16, A-H68-17 |
    | 34, 35, 40 | A-H68-18, A-H68-21 |
    | 37, 39, 41, 42 | A-H68-19, A-H68-20, A-H68-22, A-H68-23 |
    | 43 to 48 | A-H68-24, A-H68-25, A-H68-26 |
    | 49 | A-H68-27 |
    | 52 to 56 | A-H68-30, A-H68-31 |

### 3.13 Further decisions

63. **A test start before the upload (S1 §6 `startMs`, `memoryMb`; S6 §3 `checked`).** For the form `worker` the builder starts the packed bundle once, in H11's build sandbox
    and in the same worker runtime that the desktop app packs, with bindings that reach nothing and without network. It measures the time until the code has loaded and the highest memory.
    `checked` compares both with the report of each target in question: above the limit is the finding `limit_above_target` (which limit, measured, offered), above half of it a
    smaller one. Neither stops the release, because the cloud's processor is not ours; a start that the cloud itself refuses does (S6 §3). Where the builder gave no numbers the driver
    uploads the version without traffic and needs, before `migrated`. The numbers stand in the provenance, never in the configuration: they differ from machine to machine and would change
    the digest. The control plane's own process never runs an app's code. The form `container` has no test start; its proof is the health test of `verified`.
64. **The framework entry (with decision 30).** A rule for a framework holds: the adapter and its version together with the lowest version of the framework that this adapter
    accepts (lower: `framework_too_old`, with both numbers); the build command; that the last bundling is minified; and the places of decision 66. A repository that brings its
    own adapter and its own command gets no second one: the draft takes both as found.
65. **Worker code is ASCII (S6 §1).** The last bundling writes every other character as an escape (the bundler's own switch; the framework entry sets it). The packer changes
    no byte of code: it checks, and a worker file with another byte is refused (`not_ascii`, file and position). An escape put in from outside would change the meaning where
    escapes are not read, in raw template text and in some patterns. Static files are left as they are.
66. **What a framework makes new at every build (S6 §1).** The framework entry names each such place. The build id comes from the commit, through the framework's own setting;
    where only the author's settings file can set it, the draft names the missing line. A key never stays in a package: the packer puts a mark of S6 §2 in its place and the
    release fills it with a value made for this installation (H09), so two installations never share a key and a public package holds none. A framework version with a place
    that is not named gives a package marked `not reproducible`: no catalogue takes it, the page says why, and "same input, same digest" (decision 35) is not asked of it.
67. **A reader trusts no archive (S6 §1; with decision 41).** Before it writes a byte, `open` refuses with `package_unsafe` and the entry's name: an absolute path, a path with
    `..`, a link, a device or any entry that is not a file, a path that is there twice or differs from another only in letter case or Unicode form, a reserved file name, an
    entry the configuration does not list, and more bytes or entries than the head states (it counts while it reads). It writes only below a new empty folder. `fill` and the desktop app's
    unpacking use this one function, and the fuzz run of plan §6 feeds it.
68. **Long paths (with decision 35).** `ustar` holds a name of 100 bytes and a prefix of 155. Two tar libraries split a longer path in different ways or add an extension
    entry, and then the two packers do not reach one digest. So: a path has at most 255 bytes; it is split at the last `/` that leaves a name of at most 100 and a prefix of at
    most 155 bytes; a path that cannot be split so is refused at `pack` (`path_too_long`, with the path). No extension entry is ever written. The same sentence is proposed for
    S6 §1 with three fixture paths.
69. **The package of a pull request from a fork (S6 §1; with decision 41).** It is never signed. `open` takes it only with the digest of the build run that One confirmed, and
    only for a preview with withheld rights (S1 V2-11): not for production, not for a catalogue, not as an installed app on this computer.
70. **Test call and smoke calls (with decision 48; S2 "Test call").** The gateway gives the test identity only `GET` and `HEAD` on the document's health path and check paths.
    So a smoke call of a document is `GET` or `HEAD`; another method is an issue of the check (`smoke_method`), found before the build and not at `verified`. A new check
    path is a widening at the gateway (H67 decision 83): where the workspace asks for a yes there, `verified` waits with the state "waits for a yes at the gateway", which is
    no failure, and goes on by itself after the yes.
71. **People only (with decision 61).** The answer to `app.rights` (decision 25), accepting a document the reader does not fully know (decision 5), clearing a found secret in the product (an author's own `pack --clear` in their own pipeline stays as decision 37 has it, and the plan shows it),
    adding or withdrawing a signer (decision 41), and starting or undoing a move need a session that a person signed in to in a browser. The stored sign-in of the command
    line, the desktop program's session, a key, an agent and the assistant are refused; the command line makes the request, prints the address, waits and reports. CI publishes and deploys by its own rule and never answers one of these.
72. **A need of type `app` on one edge account (with decision 21).** A cloud can have rules of its own for calls inside one zone, so a worker may not reach another app's host of the same zone
    by `fetch`. Where it does not, `health` and the app's own calls go through the gateway's inner entry (H67 decision 13) by a binding that the edge cloud target
    adds for this need, and the capability report says `app: binding` so that the check can tell the author before the build.

## 4. Plugin and crate surface

| Crate | Tier | What |
|---|---|---|
| `ever-app-spec`, `ever-app-capability`, `ever-app-package` | shared, outside this repository | decision 2 |
| `crates/app-document` | library | `read`, `patch`, `draft`; `check` and `compare_rights` pass through to the shared crates; no network, no database, no clock; also linked by the desktop app |
| `crates/app-package` | library | `scan`, `open`, `verify`, `stages`; `pack` and `fill` over the shared crate; registry access only through `crates/oci` |
| `crates/plugins/app-document` | plugin | schema `p_app_document`; format `works-app`; `SpecCheck` and `PlacementCheck`; consumer of `source.changed`; programs `app-document.draft`, `app-document.move` |
| `crates/contracts/resources` | T1, additive | `ManifestFormat::declare_for` with a default; block `document` in the kind `app` |
| `crates/contracts/build` | T1, additive | `Strategy::App`; output `package` beside `image` |
| `crates/plugins/deployments` | additive | child program `deployments.bundle`; stage names in the phases of a deployment |
| `packages/plugins/app-document` | plugin | editor, issues, features and settings, stages, move |

## 5. Surfaces

Actions: `app-document.read|check|compare|update|draft|accept_draft|accept|schema`, `app-document.packages.list|get|verify`, `app-document.signers.list|add|withdraw`,
`app-document.stages.get|continue`, `app-document.move.plan|start|cancel|undo`. `app-document.accept` accepts a document of a newer version (decision 5) and asks for its release; it is in force once that release runs,
for a person only. Deploy, rollback and cancel stay H10's.

`feature_off` (decision 59) is carried as `503 not-configured` whose detail starts with `feature_off:`: while the plugin is switched off, every action answers that. There
is no error code of that name; A-H68-32 checks this form.

Routes: `/v1/app-document/…`. CLI: `ever-one app init|check|draft|pack|publish|verify|keygen|move`; `check`, `pack`, `publish`, `verify`, `keygen` work without a server. Topic:
`app-document:<workspace>` with ids only. MCP: read, check, compare and draft; update only with approval.

Console: on the app page *Document* (text with issues at the line, and a form over the same writer), *Setup* (features, settings, steps), *Releases* (nine stages, what is there,
continue), *Move*. All readable without the live stream, by keyboard and screen reader; a stage is never shown by colour alone.

## 6. Acceptance criteria

- **A-H68-1** Every S1 fixture gives the expected codes and the expected data through our reader; a rule changed here and not in the shared crate fails CI.
- **A-H68-2** The fixture results of our reader and of the TypeScript form of `ever-app-spec`, exported as JSON, are equal byte for byte after sorting keys.
- **A-H68-3** A document with 201 mistakes, 256 KiB plus one byte, depth 13 and 101 aliases is refused in under 100 ms each with its own code; an issue has line, column and, for an
  unknown key, a spelling hint.
- **A-H68-4** A version 1 document gives the same resources before and after this change; a document of version 3 does not come into force by itself, the app runs on, and an
  accepted one does.
- **A-H68-5** Push with errors: no release starts, the running release and its pointer are unchanged, commit status is red with the first issue; the next good push releases.
- **A-H68-6** The fixture with a web process, a worker process, a private helper and PostgreSQL deploys on `target-node` and on a cluster with today's strategies; the helper is not
  reachable from outside or from another app.
- **A-H68-7** With `alternatives: [worker, container]` an edge target gets a bundle and a server gets processes, from one commit; the release names the form.
- **A-H68-8** Settings: a generated value is equal in two releases; an uploaded file arrives unchanged; a wrong pattern is refused at entry; a secret in the document is refused and
  its text appears in no log, issue or answer.
- **A-H68-9** A feature with three settings is off with two of them and on with three; each right is shown with the app's words marked as such.
- **A-H68-10** A document that proposes `public` is deployed as `members`; a later commit with `public`, a `tokenOnly` route or a foreign origin raises one `app.rights` request, and
  five pushes still leave one. A yes for an older hash changes nothing.
- **A-H68-11** One value set in document, target, environment and by a person: the person's is used and the page names all four; `environments.*.access` that is wider is refused.
- **A-H68-12** The check gives the same bytes on two machines for 50 pairs of document and report; an app with `postgres` on a report with `sqlite` gives `sql_engine_unavailable`
  and names the target that fits, and no provider call was made that writes.
- **A-H68-13** The report changes between plan and approval: the approval is refused with the new issues.
- **A-H68-14** For 200 generated changes on 40 documents with comments, the text outside the changed node is byte for byte the same and the new text reads to the wanted data.
- **A-H68-15** Two people change different values at the same time: both commits are there. The same value: the second one is asked. The branch is protected: a pull request is
  opened. No push by force in the recorded calls.
- **A-H68-16** For 30 sample repositories the draft names the right framework, start and port in at least 26; every field is marked found or guessed; nothing is deployed before a
  person accepts.
- **A-H68-17** An agent's draft changes nothing outside `.works/**`, stops after 3 builds, and a repository that tells it to print its settings gets nothing.
- **A-H68-18** The same build result packed on Linux and Windows gives one digest; another file order or time changes nothing; the digest is the one in `fixtures/S6/`, so the
  TypeScript form gives it too. The shared packers give one digest on Windows, Alpine and Ubuntu, in any file order.
- **A-H68-19** A build folder with `.env`, a private key, a link to `/etc` or a file that looks like a key is refused; a cleared alarm is shown in the plan.
- **A-H68-20** `pack`, `verify` and `publish` run in a container with no One server and no network except the registry.
- **A-H68-21** One package is installed in two workspaces with different hosts and names without a build; a value with `</script>` in a script mark is encoded or refused; a mark in
  a hashed file fails the build.
- **A-H68-22** A package with one changed byte, another key, an unlisted author or a withdrawn signer is refused before anything is made; an accepted author installs.
- **A-H68-23** Attached parts list, licence notices and provenance are found by the package's digest and name the source commit.
- **A-H68-24** For every stage and both kinds of target: stop the process before and after each call of the fake, continue, and compare with a run without a stop: same end state,
  no second resource, old release served all the time.
- **A-H68-25** A second digest waits while the first runs; after a stop behind `migrated` a digest without those migrations is refused with `migrations_ahead`.
- **A-H68-26** `verified` fails when the call without a session gets a page of the app, when the health path answers 500, and when the test identity is turned away.
- **A-H68-27** Missing required setting: the old release serves; on a first install an admin sees the list, a member "not ready yet", a program the code, the tool list lacks the
  app; giving the value makes it live without another click.
- **A-H68-28** A migration with `DROP COLUMN` marked `expand` is refused at build; going back over it is not offered, with the reason.
- **A-H68-29** After 12 live releases the last 10 can go live again although the registry cleaned up; the two older packages are gone.
- **A-H68-30** A move between two fakes with 10,000 rows, 500 files and 1,000 keys: counts and hashes are equal, writes during the first copy are there, the read-only time is shown
  and kept, a `POST` in it gets `app_read_only`, a `GET` that writes is found before the switch; a failure at each step leaves the old place serving.
- **A-H68-31** Live: the notes sample moves from a cloud account to a server and back. A person of the team opens it after each move and sees the same notes and pictures.
- **A-H68-32** Feature off: the plugin's actions answer `feature_off`, a running app is unchanged, no job of the plugin runs.
- **A-H68-33** The editor, setup, stages and move pages work by keyboard and with the stream cut; the accessibility test finds no serious fault.
- **A-H68-34** The Ever Teams web interface deploys from its repository and works against an API at another address
  (live).
- **A-H68-35** An app with a need of type `app` gets the address of a picked app and of a typed one; an address with a path is refused. After the picked app is
  renamed the plan shows one changed setting; with the other app stopped the release stops before `live` and names it; removing it lists its users.

- **A-H68-36** A bundle that needs 1.2 s to start, or 140 MB, against a report of 1,000 ms and 128 MB is refused at `checked` with both numbers; the numbers stand in the
  provenance and the digest is the same on two machines; a call to the network during the test start fails (planted).
- **A-H68-37** A worker file with one character outside ASCII is refused with file and position; the packer changes no byte of code (hash before and after); the starters pass.
- **A-H68-38** Every hostile archive of `fixtures/S6` is refused by `open` before a byte is written (the folder stays empty); a path of 256 bytes is refused at `pack`; paths of
  101 and 255 bytes give the digest of the fixture in both packers.
- **A-H68-39** Two builds of one commit of a framework with a build id and keys of its own give one digest; two installations of it hold different keys; a framework version
  with an unnamed place gives `not reproducible`, and the catalogue refuses it.
- **A-H68-40** A fork's package is taken only with the confirmed digest and only for a preview with withheld rights; production and the catalogue refuse it.
- **A-H68-41** A smoke call with `POST` is an issue before the build; a release with a new check path waits for the yes at the gateway and then goes on without a new release.
- **A-H68-42** Each act of decision 71 is refused for the command line's session, the desktop session, a key, an agent and the assistant; the command line prints an address.
- **A-H68-43** A framework below the adapter's lowest version gives `framework_too_old` with both numbers; a repository with its own adapter and command gets no second one.

## 7. Not in this spec

Builders and registries (H11). The release queue, approvals, rollback rules and windows (H10). Catalogue pages, review and updates offered to people (H22). The plan screen, ledger
and lease at an edge cloud. The gateway and its pages (H67). What runs a worker on an own server (H43 as amended). Sessions in which a person or an agent changes code.
Documents of another `kind`.

## 8. Questions and the defaults applied

- **Q-H68-1** Do both readers give the same issues and plans? Yes: the shared rules agree; the two YAML steps agree once both follow S1 §1, whose vectors are in `ever-co/primitives`.
- **Q-H68-2** Can the writer keep comments in every shape of YAML? Yes, held to the patch vectors. Where a shape does not allow it, the writer replaces only the changed node as
  a whole, and says which comment inside it is lost before it writes. A value through an alias is refused (decision 28).
- **Q-H68-3** Are packages without compression too large in practice? No: they stay below the limits of decision 38; a small Next.js app is 1.3 MB.
- **Q-H68-4** Closed: S1 §3.6 has `group` (decision 15).
- **Q-H68-5** How long may a move keep an app read-only? *Default:* 30 minutes planned; above that the plan asks for a date and time.
- **Q-H68-6** May a document in One (no repository) be exported? *Default:* yes, as the file it is.

## 9. Constitution check

I: two libraries, one plugin, contracts only extended; the format joins a slot that has two others. III: the document stays in Git; One keeps its hash, issues and the version in
force; writes are read again, merged, never forced. IV: pages work without the stream. V: limits of decision 60 and one chunk per page. VII: fixtures, crash runs and real
PostgreSQL. VIII: commands work without a server. IX: §5. X: additive; old manifests keep their meaning. XII: what a target cannot do is said before, and a draft says what it
guessed. XIII: the desktop app uses the same libraries.

## 10. Amendments to other specs (additive only)

- **H01** decisions 18 and 19: the kind `app` gets the optional block `document`; `works-app` is a third manifest format; export writes `.works/works.yml` when the app came from
  it. Decision 29: a workload's process gets the optional `reach`; `app` marks a helper only its app's own processes reach (decision 12), and a process without it serialises
  and hashes as before. A route to a process with it is refused. The block `document` also keeps the kinds of target the document excludes (`targets.<kind>.supported: false`), so
  the app is refused on them where it is placed; to a document a pool of servers is `node` and a cluster written to through Git is `kubernetes`. An import that names no target is
  judged as for a server, or as for a cluster when the document excludes servers; one that excludes both is refused (`target_excluded`). A change of the app to more than one copy of
  a process beside an SQLite file is refused like the import of one (`sqlite_one_copy`).
- **H04** (the node's desired state): a process may name `extra_networks`, the networks it joins besides `network`, `app_aliases`, more names it is reached by on its app's own
  network, and `app_only`, for a helper that joins its app's network alone (its `network` stays its environment's, which an agent that predates it joins it to alone); the agent
  joins a new container to them by its alias (and those names) before it starts, and on every apply connects each running container of a process to the networks it joins and is
  not on, and disconnects it from One's networks it no longer joins, without a restart. An app's own network carries `ever.app-network` (its name); the agent removes a network
  once no process on the node joins it and no container is on it. The node reports the networks each container is on, and states `app-network` on a process whose replicas are on
  its app's own network.
- **H05** decision 5: besides the network of its project-environment, an app with a helper only it reaches that answers on a port gets a network of its own,
  `ever-<project>-<env>.<app>`, named by the app (the workload's `app_network`, which the kind `app` sets); an environment's network never holds a dot (a dot in an id reads as
  `-`), so the dot tells an app's network from every environment's, whatever the environments are named. A ref's own instance of the app has one of its own,
  `ever-<project>-<env>.<app>_<ref>`, which the instances made for it for that ref join, so two refs on one node never share one (an app's name holds no `_`). That helper
  joins it alone. The app's other processes (a helper without a
  port among them: nobody can reach it, so it stays on the environment's network too) and the resources made for the app (its needs, H14) join it beside the environment's. The
  network is not internal: what may leave the node is as for the environment's. So on a server such a helper reaches its own app and its app's needs, and no other app of the
  environment reaches it; unlike on a cluster (H07), where its egress is the namespace's, it does not reach the environment's other resources. Joining or leaving the network is
  no change of the process's definition: the node connects or disconnects its running containers, without a restart, so a database made for the app is never replaced for it. The
  plan still says so, on the process's line: "joins `<network>`, no restart" (or "leaves"), a change in place, so a person sees that what reaches the process changes. The network
  goes once nothing joins it and nothing is on it, the app's processes or its needs'. On it, the process that answers for a resource on the environment's network (H05
  decision 5a) answers by the same host as well as by its process's name: a database made for the app by the host of the URL its driver writes (`<resource>.<env>.internal`,
  the workload's `app_host`), the app's primary process by the app's `internal_host`. So a helper reaches either by the address it is given (`EVER_ONE_INTERNAL_HOST` included).
  No other process answers by them there, and a ref's own instance answers by none, as on the environment's network. The helper itself is reached on the app's network by its
  process's name and by a host of its own, `<process>.<the app's internal_host>` (in the app `search.$EVER_ONE_INTERNAL_HOST`), a ref's helper by the same one on its network. An app
  uses the host: its other processes are on the environment's network too, where a process of another app may have the helper's bare name. Until the node's agent is upgraded, a helper is reachable as before (the agent ignores the app network, and the plan keeps saying "joins"). A
  workload without an app network runs exactly as before.
- **H06** decision 5: the host of an app with a document is published through `GatewayApps` (H67); `domains[]` of the document are wishes that a person confirms.
- **H07** (render of a workload): a resource with a `document` block renders like an `app` today; migrations run as a job before the switch; the test call of decision 48 goes
  through the cluster's gateway. Decision 12: the pods of a helper only its app reaches carry `one.ever.co/reach=app`. The namespace's default `NetworkPolicy` selects every
  pod without that label (in a namespace with no such pod, exactly the pods it selected before), and a second one of the namespace, there with or without such a helper,
  selects the labelled pods: it lets nothing in and lets them out exactly as the default one lets every other pod out. The workload gets one more `NetworkPolicy` that selects
  its labelled pods, lets in the workload's own pods alone (no other resource and no route controller) and lets them out the same way. That one goes as soon as an apply finds
  no such helper in the workload, or the workload goes; the namespace's second one stays, so a labelled pod that still runs then is not left without a policy, which would open
  it to the whole cluster: nothing reaches it any more, its own app included. A workload without such a helper renders exactly as before.
- **H09** decisions 12 and 14: settings may come from a document (reason, link, group, pattern, file); the resolver answers "missing" as a state, not as an error, for decision 49.
- **H10** decisions 1, 9, 12 to 18: stage names for resources with a document; child program `deployments.bundle`; the state `waiting_settings`; `continue`; the set of digests the
  registry must keep also has the packages and always the last 10 live releases (today: images of the newest 50 releases of any result); rollback asks the check whether it is
  possible.
- **H11** decisions 8, 18, 25 to 33: strategy `app` (output: package); the document's hash is part of the fingerprint; the registry keeps artifacts that are no images, with their
  attached parts; `ImageSigners` and `ImageVerifiers` also sign and check a package; a verifier may be given a list of outside keys.
- **H12** decisions 9 to 13 and 15: a preview reads the document of its own branch; from an untrusted branch it gets no production needs, connections or app rights (S1 V2-11).
- **H14** (database resources): the spec gets the optional `app_network`, the name of the app the database was made for; the import of an App document sets it on each
  database it makes for an app with a helper that answers on a port, and a server then runs the database on that app's own network too (H05), where it also answers by
  its URL's host (the workload's `app_host`). A cluster ignores both.
- **H15** decisions 28 and 32: restore "into another target" as a step of a move; a changed-since copy for files.
- **H22** decisions 1, 11, 12, 23, 24: a template may be an App document with a package digest; signed bundle and package use the same list of accepted signers; `catalog.draft`
  uses `app-document.draft`; the card shows form, targets and licence class from the package.
- **H37** decisions 3 and 4: `.works/works.yml` is found first; import from it needs no mapping; export may write it.
- **H42** decision 15: `framework` results that are one worker and files are packed by strategy `app`.
- **H43** decisions 4 to 7 and 13: a `worker` document becomes one function unit on servers and clusters (second phase, marked "preview"); same compatibility date.
- **H44** decisions 1 to 9: needs `keyValue`, `queue` and `vectors` of a document are fulfilled by its stores on own targets under the names of S1 §3.2.
- **H48** decisions 24, 25, 27, 32: `.works/works.yml` is the app's file and `ever.yml` the workspace's; `document:` points from one to the other; write-back into `.works` uses the
  writer of §3.5, not `registry::Node`, which drops comments.
- **H62**: commit status and pull request comment show issues, the comparison of rights and the stage reached.
- **The edge cloud target** (a later spec): the issues shown in a plan are those of decision 22.
