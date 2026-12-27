# Plan H57: collaboration

Spec: [spec.md](spec.md). Constitution check: spec §10. Decision numbers below are the spec's.

## 1. Data model

```sql
-- p_comments
CREATE TABLE p_comments.threads (
  id TEXT PRIMARY KEY,                       -- cth_…
  workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT NOT NULL, resource_id TEXT,
  ref_key TEXT NOT NULL DEFAULT '', number INT NOT NULL, page TEXT NOT NULL, anchor JSONB NOT NULL,
  release_id TEXT, deployment_id TEXT, commit_sha TEXT,
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','resolved')),
  visibility TEXT NOT NULL DEFAULT 'all' CHECK (visibility IN ('all','team')),
  detached BOOLEAN NOT NULL DEFAULT false, assignee TEXT, work_item JSONB, fix_run_id TEXT,
  created_by JSONB NOT NULL,                 -- { kind: member|guest|agent|external, id, name }
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(), resolved_at TIMESTAMPTZ, resolved_by JSONB,
  UNIQUE (project_id, number)
);
CREATE INDEX threads_page ON p_comments.threads (project_id, page, status);
CREATE INDEX threads_ref  ON p_comments.threads (project_id, ref_key) WHERE status = 'open';
CREATE TABLE p_comments.comments (
  id TEXT PRIMARY KEY, thread_id TEXT NOT NULL REFERENCES p_comments.threads(id) ON DELETE CASCADE,
  author JSONB NOT NULL, origin TEXT NOT NULL,          -- web|api|vcs|chat|tracker|agent
  body TEXT NOT NULL, mentions TEXT[] NOT NULL DEFAULT '{}', reactions JSONB NOT NULL DEFAULT '{}',
  capture_id TEXT, history JSONB, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), edited_at TIMESTAMPTZ,
  deleted_at TIMESTAMPTZ
);
CREATE TABLE p_comments.captures (            -- objects through the storage contract; never bytes here
  id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, kind TEXT NOT NULL,       -- screenshot|snippet|file
  object_key TEXT NOT NULL, bytes INT NOT NULL, content_type TEXT, delete_after TIMESTAMPTZ
);
CREATE TABLE p_comments.sync_targets (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, kind TEXT NOT NULL,
  config JSONB NOT NULL, sealed BYTEA, rule TEXT NOT NULL DEFAULT 'all', enabled BOOLEAN NOT NULL DEFAULT true);
CREATE TABLE p_comments.sync_refs (thread_id TEXT, target_id TEXT, external_ref TEXT, published_hash TEXT,
  published_at TIMESTAMPTZ, error TEXT, PRIMARY KEY (thread_id, target_id));
CREATE TABLE p_comments.inbound_seen (target_id TEXT, delivery TEXT, seen_at TIMESTAMPTZ, PRIMARY KEY (target_id, delivery));

-- p_toolbar
CREATE TABLE p_toolbar.keys (environment_id TEXT, key_id TEXT, public_key BYTEA NOT NULL, sealed_private BYTEA NOT NULL,
  created_at TIMESTAMPTZ NOT NULL, retired_at TIMESTAMPTZ, PRIMARY KEY (environment_id, key_id));
CREATE TABLE p_toolbar.settings (scope TEXT, scope_id TEXT, settings JSONB NOT NULL, PRIMARY KEY (scope, scope_id));
CREATE TABLE p_toolbar.sessions (id TEXT PRIMARY KEY, environment_id TEXT NOT NULL, holder JSONB NOT NULL, tools TEXT[] NOT NULL,
  host TEXT, issued_at TIMESTAMPTZ NOT NULL, expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ);
CREATE TABLE p_toolbar.mints (token_hash BYTEA PRIMARY KEY, account_id TEXT, environment_id TEXT, expires_at TIMESTAMPTZ,
  used_at TIMESTAMPTZ);                        -- one-use production links

-- p_sharing
CREATE TABLE p_sharing.links (id TEXT PRIMARY KEY, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, scope JSONB NOT NULL,
  token_ref TEXT NOT NULL,                    -- H41's share token id; the token itself is never stored here
  permission TEXT NOT NULL CHECK (permission IN ('view','comment')), draft BOOLEAN NOT NULL DEFAULT false,
  verify_email BOOLEAN NOT NULL DEFAULT true, bound_email_hash BYTEA, visitors INT NOT NULL DEFAULT 0, last_used_at TIMESTAMPTZ,
  created_by TEXT, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ);
CREATE TABLE p_sharing.guests (id TEXT PRIMARY KEY, link_id TEXT NOT NULL, name TEXT, email_hash BYTEA, sealed_email BYTEA,
  code_hash BYTEA, code_expires_at TIMESTAMPTZ, attempts INT NOT NULL DEFAULT 0, verified_at TIMESTAMPTZ, erased_at TIMESTAMPTZ);
CREATE TABLE p_sharing.requests (id TEXT PRIMARY KEY, project_id TEXT, scope JSONB, requester JSONB, state TEXT NOT NULL DEFAULT 'open',
  decided_by TEXT, decided_at TIMESTAMPTZ, link_id TEXT);

-- p_reviews
CREATE TABLE p_reviews.reviews (id TEXT PRIMARY KEY, workspace_id TEXT, project_id TEXT NOT NULL, label TEXT NOT NULL,
  subject JSONB NOT NULL,                     -- { preview | deployment }, commit_sha, release_id
  commit_sha TEXT NOT NULL, required JSONB NOT NULL, checklist JSONB, require_resolved BOOLEAN NOT NULL DEFAULT true,
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','approved','changes_requested','stale','dismissed')),
  requested_by TEXT, due_at TIMESTAMPTZ, created_at TIMESTAMPTZ NOT NULL DEFAULT now(), decided_at TIMESTAMPTZ);
CREATE INDEX reviews_commit ON p_reviews.reviews (project_id, commit_sha, label);
CREATE TABLE p_reviews.reviewers (review_id TEXT, reviewer JSONB, state TEXT NOT NULL DEFAULT 'pending', ticks JSONB,
  decided_at TIMESTAMPTZ, PRIMARY KEY (review_id, reviewer));
-- also: templates (id, workspace_id, name, items); rules live in project settings (p_reviews.settings: project_id, settings)

-- p_drafts
CREATE TABLE p_drafts.sessions (id TEXT PRIMARY KEY, environment_id TEXT NOT NULL, resource_id TEXT, holder JSONB NOT NULL,
  issued_at TIMESTAMPTZ NOT NULL, expires_at TIMESTAMPTZ NOT NULL, revoked_at TIMESTAMPTZ);

-- p_activity
CREATE TABLE p_activity.items (id TEXT NOT NULL, workspace_id TEXT NOT NULL, project_id TEXT NOT NULL, environment_id TEXT,
  resource_id TEXT, kind TEXT NOT NULL, verb TEXT NOT NULL, actor JSONB NOT NULL, title TEXT NOT NULL, detail JSONB,
  subjects JSONB, group_key TEXT, folded INT NOT NULL DEFAULT 1, occurred_at TIMESTAMPTZ NOT NULL
) PARTITION BY RANGE (occurred_at);            -- monthly; index (project_id, occurred_at DESC, id DESC)
CREATE TABLE p_activity.subscriptions (account_id TEXT, project_id TEXT, filter JSONB NOT NULL, cadence TEXT NOT NULL,
  last_sent_at TIMESTAMPTZ, PRIMARY KEY (account_id, project_id));
```

## 2. Contracts

| Crate | Contents |
|---|---|
| `crates/contracts/comment-sync` (new, T1) | `ThreadSnapshot { thread, comments[], link }` (no `team` thread ever enters one), `SyncTarget`, `ExternalRef`, `InboundOp`, `Delivery`, trait `CommentSync` (decision 12), registry `CommentSyncs`, marker helpers (`ever:<comment id>`), conformance C1–C6: publish, republish unchanged = no call, inbound reply / resolve / reopen, forged signature, echo dropped, provider outage and retry |
| `crates/contracts/edge` (additive) | module `collab`: `SessionToken` (`v1.<environment>.<expiry>.<holder>.<tools>.<key id>.<signature>`; mint in One, verify anywhere), `CollabTable { keys, per-host settings, revoked ids, bundle hash }`, stage id `collab`, fragment id `toolbar`; module `draft`: `DraftToken`, `verify`, the header rule (strip from clients, set after verification), the cache-bypass flag. A route with a toolbar or draft setting enters the director (H40 decision 3's list gains both). Providers and `edge-fake` implement nothing new: both modules run in the director |
| `crates/contracts/deploy` (additive) | slot `ReviewStates` (decision 35; no provider → `none`); `reviews` registers as a `DeployHolds` provider and a `StepKinds` kind `review` |
| `crates/contracts/vcs` (additive) | normalised action `comment_edited { comment_ref, body, editor_login, editor_permission }`; `commented` also for the three `/ever` thread commands; default: not forwarded |
| `crates/contracts/notify` (additive) | category `collaboration`; `EventSpec`s of decisions 9, 29, 36; optional `ChatInbound { verify(headers, body) → InboundMessage }` on a chat kind (default none) |
| Slots owned here | `ShareTokens` (in `crates/contracts/edge::rules`, filled by H41's `protection`: `create(scope, hours, max_visitors) → { id, url }`, `revoke(id)`, `describe(id)`), `ThreadContexts` (filled by `comments`, read by H52: `context(thread) → ThreadContext` marked as data), `ReviewStates` |
| `crates/contracts/bindings` (additive) | `FlagOverride` token (`verify(keys) → { holder, map }`); evaluation context key `ever.override`; the gateway applies it for one request when the variant is declared |
| `crates/contracts/node-proto` (additive) | command `collab.apply { environment, keys[], settings, bundle_hash }`; older agents ignore it (capability `collab` false → hand-written tag only, drafts refused at save) |
| Fakes | `commentsync-fake`; `vcs-fake` gains comment commands and edits; a test provider of `ShareTokens`; `notify-fake` with `ChatInbound` |

## 3. Programs, schedules and consumers (H02)

| Name | Kind | What it does |
|---|---|---|
| `comments.sync.publish` | debounced job per (target, pull request or channel), 30 s | snapshot → `publish` → `sync_refs`; skips when the hash is unchanged; back-off on failure |
| `comments.sync.inbound` | consumer of `source.pull_request` (`commented`, `comment_edited`) and of the HTTP inbound routes | dedupe by delivery → authorise the actor → apply the op → publish to the other targets once |
| `comments.on_deploy` | consumer of `deployment.succeeded`, `preview.destroyed`, pull-request `merged` | newer-deployment marker; detach; follow the merge (decision 6) |
| `comments.captures.reap` | schedule daily | deletes objects past `delete_after` |
| `toolbar.keys.rotate` | schedule daily | a new key at 90 days, the old one retired after 24 h; pushes `collab.apply` |
| `sharing.expire` | schedule every 5 minutes | expired links and their sessions; guest records 30 days after their last link |
| `reviews.on_release` | consumer of `preview.ready`, `deployment.succeeded` | creates reviews by rule; marks `stale` (path globs through H08's changed files) |
| `reviews.status` | coalesced job per (commit, label) | `set_commit_status`; signals waiting `DeployHolds` and flow steps |
| `activity.ingest` | durable consumer of the outbox | a mapping table event type → item (kind, verb, title template, allow-listed fields); folds by `group_key` within 10 minutes |
| `activity.digest`, `activity.prune` | schedules (daily, weekly; monthly) | subscriptions through H17's `notify.requested`; partitions older than 400 days dropped |

No route calls a Git host, a chat service or a node directly: writes append to the outbox and the jobs above do the
calls.

## 4. Edge, director and the toolbar bundle

- **Stage `collab`** runs after `access` (it needs H41's verified identity) and before `release`. Request side:
  answers `/_ever/toolbar/*` itself (files from the agent's embedded bundle; `session`; `api/*` forwarded to One at
  `/v1/toolbar/edge/*` with the node's mTLS identity and the session token, 10 s timeout, body ≤ 1 MiB); turns
  `?ever-toolbar=`, `?ever-draft=` into cookies and redirects without them; verifies `__ever_draft` and applies
  `edge::draft`'s rules. Response side: hands fragment `toolbar` to H54's `inject` only for a valid session. The
  decision path reads memory only; `api/*` is the only call to One and only session holders can cause it (rate limit
  20/s per session).
- **The bundle** (`packages/toolbar`): `toolbar.js` (loader) and `app.<hash>.js`, built by the console's toolchain
  with SolidJS and no shell dependency, embedded in the agent binary (`include_bytes!`), so a node serves the version
  it was released with. CI fails above 3 KiB and 90 KiB compressed.
- **Anchoring** (in the bundle, with a Rust twin for tests of stored anchors): build — stable hook, else structural
  path, plus a text quote for text selections; resolve — selector, then quote (exact with prefix and suffix scoring),
  else detached. **Capture:** clone the subtree, inline computed styles, blank the marked fields, render through SVG
  `foreignObject` to a canvas, encode WebP, show for approval, upload to a signed object URL from
  `comments.captures.begin`.
- **Kubernetes:** H40's cluster director runs the same stage; the bundle comes from the in-cluster agent image.

## 5. Frontend

`packages/toolbar` (above). Console packages: `comments` (tab with threads by page, detached and resolved lists, reply
and resolve, sync targets form), `sharing` (Share dialog: link options, invitations, guests, requests), `reviews`
(card with reviewers, checklist and state; rules and templates forms), `drafts` (sessions list, "open in draft mode"),
`activity` (project feed with filters, live, subscription form). All use the kit; lists are keyset-paginated; every
state that is stale, detached or offline is labelled.

## 6. Tests

| Tier | What |
|---|---|
| Unit | selector builder and resolver fixtures (hooks, hashed classes, moved and removed elements); text-quote matching; body sanitiser; token formats (session, draft, flag override: sign, verify, expiry, wrong environment, rotated key); summary-comment renderer (escaping, no `team` thread, no email); staleness by path globs; feed mapping and folding; the 30 accessibility rules |
| Integration on real Postgres | every program of §3 with crash injection; visibility matrix (member, guest, agent, external × `all`, `team`); sync loop guard; guest limits and erasure; review gate with `DeployHolds` and flow fakes; retention under the fake clock |
| Conformance | C1–C6 on `commentsync-fake`, `commentsync-vcs` (fixtures of the four hosts), `commentsync-chat` and `commentsync-webhook` (local receivers) |
| End to end (`node-sandbox`, headless browser) | spec scenarios 1–8; the byte-identity check of A-H57-7; the policy matrix; the size and main-thread budget; two browsers for flag overrides; planted secrets, emails and bodies for every absence assertion, each with a control |

## 7. Phases

1. Comments: model, actions, notices, captures store, console tab (A-H57-1, 3, 4).
2. Toolbar: keys, sessions, stage `collab`, bundle, comment mode, captures, budget, policies (A-H57-2, 7–10).
3. Sync: pull requests, chat, work items (A-H57-5, 6).
4. Share links and guests (A-H57-13, 14).
5. Reviews, commit check, gates (A-H57-15–17).
6. Draft mode (A-H57-18).
7. Toolbar tools: switch, request, flags, checks, social card (A-H57-11, 12).
8. Activity feed, agent fix, export and retention (A-H57-19–21); later: presence and the extension. Surface parity and
   docs close every phase (A-H57-22).
