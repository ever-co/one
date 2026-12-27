# Spec 005: Breadth

**Parent:**
- [spec 001](../001-platform/spec.md).
- [rules.md](../001-platform/rules.md): R5, R11, R14, R17, R18, R25, R61, R70, R71, R74, R80, R84, R90–R94 and R143.

## 1. Scope

| Piece | What it does |
|---|---|
| `search` | Cross-entity search for `/search?q=` and the command palette. Backed by Postgres full-text search, indexed by an outbox consumer. |
| `contact` | `/contact?reason=`. Stores sales leads in `p_contact.leads`, emails `ONE_CONTACT_NOTIFY`, rate-limits submissions, publishes `contact.lead_created`. |
| `flags` contract + `flags-db` | Feature flags: a global switch, allow-lists by account and workspace, and percentage rollouts. `/v1/flags` returns the session's evaluated flags. Staff manage them. |
| `analytics` contract + `analytics-db` | Pseudonymous product events (account and workspace ULIDs only), fed by the outbox and a client beacon. A consent banner in the shell. |
| `staff` contract | Lets plugins ask whether a request comes from elevated staff without depending on `admin`. |
| `secrets-doppler` | A Doppler backend, one service token per binding. |
| compute sandboxes | Lists only the sandboxes that have a provider (R84). |
| `collaboration` | Presence rooms over `/rt/presence`: avatars and cursors (D7). |
| `vcs-gitlab` | GitLab via OAuth (`api` scope), self-managed base URL, platform-created project hooks. |

Personalization (R90–R94) is specified and not built: §3.

## 2. Decisions

1. **Search.**
   - What is indexed (constitution III: never repo content):
     - projects: name, slug, repo;
     - members: name and email, within the workspace;
     - domains;
     - deployments: environment, URL, short SHA;
     - webhook endpoints;
     - actions: their descriptions.
   - Secret names are not indexed.
   - Every document records the permission it needs, and results are filtered by the person's permissions in the workspace.
   - `q` is trimmed and capped at 256 characters, and a blank `q` redirects to `/`.
   - Ranking uses `websearch_to_tsquery('simple')` with prefix matching and `ts_rank_cd`; slugs also match by `ILIKE`.
   - Pages use a keyset (R74).
2. **Contact.**
   - Signed-in only (the page sits behind auth).
   - `reason` is free-form, up to 64 characters, defaulting to `Enterprise`.
   - Every field has a length limit, checked on the server.
   - 5 submissions per account per hour.
   - Mail is best-effort: a lead is never lost because mail failed.
   - Staff read leads in `admin`.
3. **Flags.**
   - Evaluated server-side only.
   - Percentage rollouts hash `(key, account)`, so a person's result is stable.
   - Flags never gate anything a local `0` can do (R5).
   - Managing flags needs the `admin:flags` staff scope.
4. **Analytics.**
   - Events are pseudonymous: account and workspace ULIDs only, never email, name or claims (R91).
   - `analytics-db` stores first-party events and is consent-gated in the browser. Outbox-derived server events are aggregate product signals with no personal data.
5. **Doppler.**
   - One service token per binding, stored as a `secrets-ever` value by name. There is never a platform-wide token: a shared one would let a tenant address any project.
   - The project maps to the Doppler project, and the environment to the Doppler config.
6. **Sandboxes (R84).**
   - The list shows only providers that exist: `node:vm`, `agentos` and `vercel-sandbox`.
   - A sandbox Zero has no provider for is not listed. A project whose `ever.yml` selects one keeps the selection, shown as `selected-but-unprovisioned`.
7. **GitLab watches are per team.**
   - Each team that connects a GitLab project adds its own push hook, with its own secret and its watch id in the hook URL (`/v1/hooks/gitlab/<watch>`).
   - The watch is keyed by GitLab's stable project id and the repo path GitLab itself reports, never the typed URL. It follows renames.
   - HEAD and diffs are read with a token of one of the team's own members. When that member leaves the team or disconnects GitLab, the watch moves to another member who can see the project. If nobody can, the watch stops and its hook is removed.
   - A push from a team's hook reaches only that team's projects (`Push.workspace`). An unknown watch and a wrong secret both answer 401.
   - Disconnecting revokes the token at GitLab. A token refresh holds the connection's row lock, so a single-use refresh token is never spent twice.
8. **Presence limits.**
   - 16 sockets per account, 256 rooms per team and 200 sockets per room. Over any of these, the handshake answers 429.
   - Cursor frames above 30 a second are dropped, and a socket that keeps flooding is closed.
   - Each room has its own lock and serialises its snapshot once per tick. Frames carry `you` (the socket's member id) instead of a per-recipient `self`.
   - Every minute the socket re-checks the session and team membership under the team's SSO rule. A socket silent for 90 s is closed.
9. **Analytics beacon.**
   - Accounts get a burst of 10 calls, refilled at 20 a minute, and 5,000 stored client events a day.
   - Only the events and keys on an allowlist are kept (`page.viewed` with `path`, a route pattern). Any other event or key is dropped before storage, and the R91 scrub still runs after the allowlist.
10. **Same rules on every surface.**
    - Search and presence go through `TenancyAuthorizer::effective_permissions`. It applies membership, the team's SSO requirement (R24) and an API key's workspace and scopes, exactly as `authorize` does.
    - `/v1/flags` sends only the flags that are on, so the names of unreleased features never reach a browser.
11. **Doppler writes stay in scope.** Reads may fall back from a project to its team's binding. Writes (`set` and `delete`) need the target's own binding, so a project can never change the team's Doppler config.

## 3. Not built: personalization

Personalization (R90–R94) renders a hosted site per visitor class. It waits for the framework to settle four points of
Zero 032:
- the shape of the policy schema;
- the class id format (`l:..|r:..` against `^[a-z0-9-]+$`);
- the namespace vocabularies;
- which audiences are canonical;

and to support invalidation per class. The platform's side is then:
- visitor sign-in on site hosts, with sealed short-lived thin claims and no visitor rows;
- an `AuthSource` adapter in the site container;
- a cache shared between a site's replicas;
- `/v1/personalization/*`;
- the `cache:invalidate` permission (R93).

A runner that works outside the cluster must reach the relay (R141), and a runner service that persists its job inputs gets
a per-job token in them, never the job's environment.
