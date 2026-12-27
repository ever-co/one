# Spec 002: projects and the assistant

**Parent:** [spec 001](../001-platform/spec.md) (D1–D21), [rules.md](../001-platform/rules.md) (R1–R9, R40–R45, R50–R57, R70, R100, R130), [plan.md](../001-platform/plan.md) §3.2 and §3.9.

## 1. Scope

| Plugin / crate | What it does |
|---|---|
| `crates/registry` (T2) | The `ever-workspace` YAML format, byte-compatible with Ever Zero's local `0 ui` (R1, R40). It keeps key order, follows Zero's strict rules, and writes by read-merge (R8). |
| `crates/watch` (T2) | Zero 031's `decide()` ported to Rust. Its `decision.test.ts` vectors serve as its conformance suite, pinned to one framework version (R100). |
| `crates/crypto` (T2) | Seals secrets at rest (AES-256-GCM, rotatable `kid`, row-bound AAD), verifies webhook HMACs, and signs the RS256 App JWT. |
| `contracts/vcs` (T1) | The Git-host contract. As the person, it covers repos and files. As the watch, it reads HEAD and compares. It also defines the `vcs.push` and `vcs.installation` events. |
| `vcs-github` | Implements D15: a GitHub App with an OAuth App as fallback. Tokens are sealed user-to-server tokens, with refresh. App installation tokens power the watch. The webhook verifies the HMAC, dedupes deliveries, and writes to the outbox (R53, R56, R57). |
| `vcs-fake` | An in-memory host for e2e tests and offline development. It is opt-in only. |
| `projects` | Handles the registry repo (connect/create, sync) and projects (create, import, update, repoint, archive, delete). It also runs the watch consumer and the 15-minute reconciler, and provides the assistant's actions. |
| `contracts/model-gateway` (T1), `model-openrouter`, `model-fake` | The assistant's model goes through a provider registry. The model is configured by the operator, not picked by the user (D9). |
| `assistant` | Conversations with turns run by the worker. Its tools are the action registry filtered by the person's permissions. Destructive actions need a confirmation. Usage is stored per message (AI at cost, D18). |
| `plugin-api` actions + `/v1/actions` | One action registry serves the assistant, the HTTP API, MCP and the CLI. |

## 2. Decisions

1. **The registry format is the one Zero's strict reader accepts.** Local `0 ui` must show the same projects (R1), so Ever One writes exactly:
   - `ever.yml`: `team` plus `defaults{deployTarget,visibility,renderer}`;
   - `team.yml`: `members[{handle,role}]`;
   - `projects/<name>.yml`: `name`, `dataRepo{host,owner,repo,ref}`, `setup{seededFrom,notes}`, `render`, `deploy{target,domain,domains}`.

   Any other shape would fail Zero's parser.
2. **Registry repo per workspace, optional.** A project works without a registry, and its row records whether its entry is committed (`registry_committed`). Connecting a registry later syncs every entry. `team.yml` handles are member emails, not Git logins.
3. **The project slug is the file name.** Names are slugified into repo names, and slugs are deduplicated per workspace with `-2`, `-3`, and so on.
4. **A watch is created with every project.** It matches pushes by host, owner, repo and ref. The installation id is learned from the first delivery. Unmapped pushes are acknowledged and audited (R53).
5. **Renderer seam.** `projects` emits `project.rerender_requested`, carrying `{project_id, sha, class, action, rebake_key}`, and treats the action as accepted at that point (R52). `renderer-zero` ([spec 003](../003-operational-surfaces/spec.md)) consumes the event and runs the revalidate or the re-bake, so `projects` knows nothing about hosting or runners.
6. **The route graph is not known to the platform.** `decide()` runs with Zero's coarse fallback, which over-invalidates by section and never under-invalidates.
7. **Viewers do not get the assistant.** `assistant:use` is a `use` verb, which member and above hold. A member's assistant is offered only member actions.
8. **Destructive actions** (for example `teams.remove_member` and `projects.delete`) stop the turn, and the person confirms or declines in the panel.

## 3. Acceptance

- E2E with a fake VCS provider covers:
  - the registry files are byte-exact;
  - create, collision, read-merge preserves an out-of-band key, delete keeps the repo, re-import;
  - the watch revalidates on a content change and re-bakes on `ever.yml`;
  - viewer, member and admin limits;
  - a cross-team request gets 404.
- The assistant creates a project through a scripted fake model, acting as the person and audited as the assistant. It refuses a viewer.
- The GitHub App is tested against a test installation in the credential-gated live tier (R144).
