# Spec H62: One-flow Git deploy — from a repository to a running app in one flow, the same on every surface

**Parents:** [H01](../022-resource-model/spec.md), [H06](../027-edge-domains-tls/spec.md), [H08](../029-sources/spec.md), [H09](../030-config-secrets/spec.md), [H10](../031-releases-deployments/spec.md), [H11](../032-builds-registry/spec.md), [H14](../035-managed-databases/spec.md), [H25](../046-console-ux/spec.md), [H36](../057-programmability/spec.md), [H42](../063-framework-output-contract/spec.md), [H52](../073-ai-operator-agent-access/spec.md).

---

## 1. What this adds

The engines are their own specs: sources (H08), builds (H11), releases (H10), domains (H06), databases (H14). H62 adds
**the flow**: one path from "here is a repository" to "it runs at this address", with every question answered by a
default a person can see, and the same four calls for the console, the CLI, the API and an AI agent: **detect → dry run
→ create → follow**. H62 owns that flow and nothing else; every engine keeps its spec.

| Piece | Where |
|---|---|
| `deploy-flow.detect`: reads a repository and answers what it is and what a deploy would need, without creating anything | new plugin `deploy-flow` (`p_deploy_flow`, ids `dfl_`), calling H08's `vcs` contract and H11's detection |
| `deploy-flow.plan` (the dry run) and `deploy-flow.create` (idempotent, answers 202 with an address to follow) | `deploy-flow`, as a durable program over H01, H09, H10, H14, H06 actions |
| Pre-flight checks as a contract, one provider per check | new `crates/contracts/preflight` (T1); checks are small plugins |
| The console's "Deploy from Git" flow and the public-repository search | `packages/plugins/deploy-flow`; an addition to H25 |
| The failure explanation shown where the deploy failed | an addition to H11 (rules), H52 (the rest) |

## 2. User scenarios

1. **A public repository, no account connected (P1).** A person pastes a repository address (or
   types a project's name and picks it from the public search). Detect answers: a web app on a known framework,
   branch `main`, the build and start it would use, port 3000, variables its sample file names (two of them
   required and empty), a database it seems to want. The person accepts the defaults, fills the two variables,
   keeps "create a database", and presses Deploy. It runs at a generated domain within minutes; nothing asked for a
   Git connection. *Test:* `vcs-fake` + `workload-fake`; control: a private repository asks for a connection.
2. **The dry run says exactly what would exist (P1).** `deploy-flow.plan` lists the project, environment, resource,
   database, variables (names), domain and the first release it would create, and what it would **not** do; create
   with the same input and an idempotency key makes exactly that, once, however often it is sent.
3. **A Compose repository (P1).** The file's services and ports are read with variables interpolated; the person
   picks the primary port (ports in use on the target are marked) and may give other services their own domains.
4. **An agent deploys (P1).** An MCP client calls detect, shows the plan to its person, creates with a key, polls
   the address, and on failure reads a diagnosis with a `next` action code. No prose parsing.
5. **A deploy fails before it starts (P1).** The target cannot run containers, a required variable is empty, the
   branch does not exist, the port is taken: each is a pre-flight finding with the exact missing thing, and nothing
   was created.
6. **Push to deploy (P1).** With a Git connection the flow registers the push trigger; the Deployments page shows
   the current and the last good commit and the history.

## 3. Decisions

1. **A new plugin `deploy-flow`** owns detect, plan, create and the flow record (`dfl_`: input, findings, plan, the
   program that applied it, the result). It depends on no plugin: it calls actions through the action layer and
   contracts. It stores no repository content (constitution III): detect reads a bounded set of well-known files
   through the `vcs` contract and keeps only what it concluded.
2. **Detect is side-effect free and bounded**: at most 40 files and 2 MiB read (manifest and lock files, build
   files, the sample variables file, the stack file, the framework's own configuration); 10 s. It answers `kind`
   (`app`, `static`, `stack`, `image`), `framework` and `preset` (H42's presets), `builder` (H11's strategy), the
   default branch, the root directory candidates in a monorepo, build and start commands, the port, the runtime
   version, variables `{name, required, has_default, secret_like}` (never values), `wants` (a database engine, a
   cache), `compatibility` (what the chosen target cannot do), and `next_actions` (codes: `connect_git`,
   `set_variable`, `pick_port`, `pick_root`, `ready`).
3. **A public repository needs no connection.** Reading and deploying a public repository works anonymously through
   the `vcs` providers' public endpoints; a connection is asked for only by a private repository or by push
   triggers. The search of public repositories by name is a `vcs` capability (`search_public`), provider-neutral.
4. **The plan is the contract** (the dry run): a list of typed operations (`create project`, `create environment`,
   `create resource`, `create database`, `set variable` by name, `bind domain`, `register trigger`, `deploy`) with
   their resolved inputs, plus `skipped` with reasons. `deploy-flow.create` takes the same input, re-plans, refuses if the
   plan differs from the one the caller confirmed (`plan_hash`), and applies it as one durable program; an
   `Idempotency-Key` makes a repeat return the first answer. It answers `202` with the flow's address; the flow's
   record carries per-step state.
5. **Defaults a person can see and change**, in this order on one screen: what was detected (with the files that
   said so), the target (default: the workspace's default placement), the branch, the root, build and start, the
   port, variables, a database (create on the same target, use an existing one, none), the domain (generated first;
   "use my domain" with H06's DNS check), push to deploy (on when a connection exists). Every field is editable
   after creation (the resource model allows it; nothing is "delete and recreate").
6. **Variables:** names come from the repository's sample file and from references in the stack file; a value is
   never read from the repository; required and empty blocks create with the name of each. A generated value
   (H09's generators) is offered for names that look like application secrets. Connection variables of an attached
   database are references to its outputs (H09), not copies.
7. **Stacks:** the Compose reader of H37's `crates/formats` reports services, ports (after interpolation), volumes
   and unresolved variables; the person picks the primary port; other published services may get their own domain.
8. **Pre-flight is a contract** (`Preflight::check(input) -> findings`): target reachable and able to build or run
   this kind, port free on the target, branch exists, deploy key or connection works, required variables set, quota
   (H24), name free, domain verifiable. A finding is `{code, level, subject, fix}`; any `blocker` stops create.
   Checks are plugins, so a new target kind brings its own.
9. **Release mode is the default** (an addition to H10): health-gated switch, kept releases, rollback. The first
   deploy of a flow waits for health and reports the address only when it answers.
10. **What a deploy keeps, replaces and deletes** is a table on the resource page and in the docs, generated from
    the resource's spec (volumes kept, the image replaced, variables kept, files in the container replaced).
11. **A failure is explained where it happened**: the failed step, the cause from H11's rules when one matches,
    the last lines, and a `next` code (`fix_variable`, `retry`, `change_port`, `increase_memory`, `ask_operator`).
    `deploy-flow.diagnose` returns the same to an agent.
12. **Surfaces:** actions `deploy-flow.detect|plan|create|get|list|diagnose|search_public` (the prefix `flows.` belongs to H61); REST
    `POST /v1/deploy-flow/detect`, `/plans`, `/flows` (with `Idempotency-Key`), `GET /flows/{id}`, `/flows/{id}/diagnosis`,
    `GET /search`; CLI `ever-one deploy <repository> [--plan] [--yes]`; MCP tools of the same names; the console
    flow. Permissions: `deploy-flow:read`, `deploy-flow:create` (create also needs what each planned operation needs).

## 4. Acceptance criteria

- **A-H62-1** Detect on fixture repositories (an app per preset family, a static site, a stack, a monorepo, an
  unknown layout) answers the documented shape, reads at most its bounds, and creates no row outside its own flow
  record (table counts before and after; control: create does).
- **A-H62-2** A public repository deploys with no Git connection; a private one answers `connect_git` and creates
  nothing.
- **A-H62-3** Plan and create agree: the objects after create are exactly the plan's operations; a different input
  with the confirmed `plan_hash` is refused; the same key twice makes one flow.
- **A-H62-4** A crash at every step of the create program resumes to the same end (H02 harness).
- **A-H62-5** Each pre-flight blocker stops create with its code and leaves nothing behind.
- **A-H62-6** No value of a repository's sample file is stored; variable names are.
- **A-H62-7** Stack: ports after interpolation, the primary port picker, ports in use marked from the target.
- **A-H62-8** The same flow through REST, CLI and MCP gives the same flow record; the console flow on 1470×695 and
  390 px, light and dark.

## 5. Not in this spec

Git providers and webhooks (H08); build strategies and presets (H11, H42); the rollout itself (H10, H05, H07);
databases (H14); domains and certificates (H06); importing a project from another platform (H60 calls this flow
with a pre-filled input).

## 6. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H62-1 | A model drafting missing variables or a start command when detection finds none | Off by default; when the workspace enabled the operator, a draft is offered as a suggestion and marked as one. |
| Q-H62-2 | Where the first deploy builds when the target is a small server | On the workspace's build capacity when it has any, else on the target with a memory check as a pre-flight warning. |
| Q-H62-3 | The generated domain before the person says it may be public | Public on self-host; on Ever's cloud a preview is protected by default (Q-H41-4). |

## 7. Constitution check

I (a plugin; pre-flight checks and `vcs` providers behind contracts) ✓ · II ✓ · III (no repository content stored;
names, not values) ✓ · IV (the flow's steps are live) ✓ · V (detect bounded) ✓ · VI ✓ · VII (fixtures, controls,
crash harness) ✓ · VIII ✓ · IX (one flow, four surfaces) ✓.
