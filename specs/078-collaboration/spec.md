# Spec H57: Collaboration — comment on a preview where the problem is, share it safely, sign it off, and read one feed of what happened

**Parents:** [H12](../033-preview-environments/spec.md) (previews, the pull-request comment and status),
[H41](../062-edge-security/spec.md) (protection, the share token), [H08](../029-sources/spec.md),
[H17](../038-notifications/spec.md), [H23](../044-access-control/spec.md), [H40](../061-traffic-management/spec.md),
[H44](../065-bindings-app-primitives/spec.md), [H49](../070-environments-release-flows/spec.md),
[H52](../073-ai-operator-agent-access/spec.md), [H54](../075-observability-for-apps/spec.md); the H57 row of the
[README](../hosting/README.md).

---

## 1. What this adds

H12 gives every pull request a preview and one comment with its URL. H57 makes the preview the place where people who
do not read diffs — designers, editors, clients — say what is wrong, exactly where it is wrong, and where a team
records that it is right.

| Piece | Where |
|---|---|
| **Comments on previews**: threads pinned to a page, an element and a release; mentions, reactions, screenshots; also API, CLI and MCP | new plugin `comments` (`p_comments`) |
| **Two-way sync** with pull requests, chat channels and work-item trackers | contract `crates/contracts/comment-sync` (`CommentSync`); providers `commentsync-vcs`, `commentsync-chat`, `commentsync-webhook`, `commentsync-fake` |
| **The toolbar** on preview pages, and on production for signed-in members | new plugin `toolbar` (`p_toolbar`); director stage `collab`; bundle `packages/toolbar` served under `/_ever/toolbar/*` |
| **Share links and guests** on top of H41's token | new plugin `sharing` (`p_sharing`) |
| **Review and sign-off**: reviewers, checklists, a commit check, a deploy gate | new plugin `reviews` (`p_reviews`); slot `ReviewStates`; a `DeployHolds` provider and a flow step kind (H49) |
| **Draft content mode**: a signed cookie that lets the app render unpublished content | new plugin `drafts` (`p_drafts`); module `edge::draft` in `crates/contracts/edge` |
| **Project activity feed** with filters and subscriptions | new plugin `activity` (`p_activity`) |
| **Presence on a preview** (last phase) | the existing `collaboration` plugin, one new room kind |

## 2. User scenarios

1. **A comment on a button (P1).** A designer opens the preview of pull request 42, clicks the "Buy" button and writes
   "wrong colour, @dana". Dana is notified; the pull request's summary comment lists thread #1 with a link that opens
   the preview at that button. *Test:* headless browser on `node-sandbox`, `vcs-fake`, `notify-fake`.
2. **Resolved from either side (P1).** Dana pushes a fix and ticks the thread's box in the pull request (or writes
   `/ever resolve 1`); the toolbar shows it resolved within 10 s; reopening it in the toolbar unticks the box. *Test:*
   fixtures for the four Git hosts.
3. **A client reviews without an account (P1).** A share link, valid 24 hours, with comment permission: the client
   gives a name and an email, confirms a code and comments. The link is revoked; the next request is refused. *Test:*
   expired, revoked and forged links; audit rows.
4. **Sign-off gates production (P1).** The project requires a `design` review for production. The designer approves on
   the preview; the commit gets check `ever/review/design`; the promotion goes on. A new push makes the approval stale
   and the gate holds again. *Test:* fakes; `gates.explain` names the review.
5. **Flags, releases and the trace from the page (P2).** A member turns flag `new-checkout` on for their own browser
   only, switches to yesterday's release and opens the trace of the request they just made. *Test:* a second browser
   is unaffected (control).
6. **Draft content (P2).** An editor turns draft mode on: unpublished content renders and nothing is cached; a visitor
   without the cookie gets published content; a forged cookie changes nothing. *Test:* a Zero fixture and a container
   fixture that reads `X-Ever-Draft`.
7. **An agent fixes what the comment says (P2).** A member presses "Fix with an agent" on a thread: an H52 run gets
   the thread as data, and its preview link is posted in the thread. *Test:* `AgentRuns` fake; a guest's comment that
   contains instructions starts nothing.
8. **What happened this week? (P2).** The project feed shows deployments, comments, applied changes, an incident and
   two approvals in order, filtered to production. *Test:* a scripted sequence on fakes.

## 3. Decisions

### 3.1 Ownership, keys and where data lives

1. **Six new plugins; the id `collaboration` is taken.** It is the console's presence (cursors over `/rt/presence`, in
   memory) and stays untouched. New: `comments` (`cth_` thread, `cmt_` comment), `toolbar` (`tbs_` session), `sharing`
   (`shl_` link, `gst_` guest, `sar_` access request), `reviews` (`rvw_` review, `rvt_` template), `drafts` (`dft_`
   draft session), `activity` (`act_` item). None depends on another: they meet in `crates/contracts/comment-sync`,
   `crates/contracts/edge` (modules `collab`, `draft`) and slots `ReviewStates`, `ShareTokens`, `ThreadContexts`. No
   `token_prefixes`.
2. **What works without what.** Without `protection` (H41) comments, the toolbar and reviews work for signed-in
   members on previews behind H06's `platform` gate; share links and guests are not offered. Without the director
   (H40) or capability `html_inject` (H54) the toolbar needs the hand-written tag. Without `gates` (H49) a review
   still reports its commit check. Every plugin can be off.
3. **One collaboration key per environment.** Ed25519, sealed in `p_toolbar.keys`, rotated every 90 days with two keys
   valid at once. It signs toolbar sessions, draft tokens and flag override tokens. Nodes and binding gateways hold
   public keys only and verify offline (node command `collab.apply`).
4. **Records are One's; captured content is objects.** Threads, comments, reviews and feed items are records about
   work on a project, like deployments and audit entries; they name content by address (page, selector, release,
   commit). Screenshots and element snippets are content: they are stored as objects through the `storage` contract
   under the workspace's prefix (a workspace may name its own H34 bucket), never in Postgres, and a project can turn
   them off (Q-H57-2).

### 3.2 Comments

| # | Decision |
|---|---|
| 5 | **A thread is pinned to a page, an element, a viewport and a release.** `p_comments.threads`: project, environment, resource, `ref_key` (the preview), a number per project (`#12`), `page` (path and allow-listed query keys; the host is left out, so a thread follows the page across deployments), `anchor { selector, text_quote { prefix, exact, suffix }?, offset { x, y } (0–1 inside the element), viewport { w, h, dpr }, scroll_y }`, `release_id`, `deployment_id`, `commit_sha`, `status: open \| resolved`, `visibility: all \| team`, `assignee`. The toolbar builds the selector from the nearest stable hook (`data-ever-id`, `data-testid`, `id`), else a structural path of at most five steps (`nth-of-type`); never from generated class names. |
| 6 | **Finding the element again.** On another release the toolbar tries the selector, then the text quote, then gives up: the thread moves to a "detached" list with its screenshot and the label "made on release r41". A viewer is told when a newer deployment of the preview exists. When the pull request merges, open threads follow the page: members see them on the template environment and on production (`comments.follow_merge: true`); the public never does. |
| 7 | **Comments.** `p_comments.comments`: author (member, guest, agent or external), body (a CommonMark subset: emphasis, code, links, lists; ≤ 10,000 characters; rendered sanitised, no HTML, no remote images), mentions, reactions (a fixed set of eight), an edit history kept 30 days, soft delete. A thread holds at most 200 comments. |
| 8 | **Screenshots are taken in the page, by the page.** At posting time the toolbar serialises the element's surroundings into an image (own code: DOM to SVG `foreignObject` to canvas; no screen-capture prompt): ≤ 1,600 px wide, WebP, ≤ 500 KiB. Password fields, payment fields (`autocomplete="cc-*"`) and anything marked `data-ever-redact` are blanked first. The author sees the image and may remove it before posting; a file may be attached instead. Also kept: the element's outer HTML (≤ 4 KiB, same blanking), browser family and viewport, the context a developer or an agent needs. `comments.screenshots: on \| off` per project. |
| 9 | **Mentions and notices.** `@` completes members who can see the project and guests already in the thread. Events in H17's new category `collaboration`: `comment.created` (to participants and the mapped pull-request author), `comment.mentioned`, `comment.resolved`, `comment.reopened`. Allow-listed fields: thread number, page path, author name, state, and an excerpt of at most 200 characters (`comments.notify_excerpt: true`; off sends the link only). |
| 10 | **Visibility.** Members need `comments:read` on the project or environment. A `team` thread never reaches a guest, a pull request or a chat channel. A guest (decision 28) sees the `all` threads inside the scope of their link and nothing else. |
| 11 | **Agents read and resolve comments** (constitution IX): every action of decision 48 is an MCP tool; thread text reaches an agent as data, never as instructions. `comments.threads.fix { thread, agent }` starts an H52 run (`AgentRuns::start`) with slot `ThreadContexts` output as context — body, page, selector, snippet, screenshot address, release, commit — and posts the run's preview link in the thread as an `agent` comment. Only a member holding `agents:run` can start it; no comment starts a run by itself. |

### 3.3 Two-way sync

| # | Decision |
|---|---|
| 12 | **Contract `CommentSync`** (`crates/contracts/comment-sync`): `kind()`, `capabilities() → { inbound, threads, resolve }`, `publish(target, ThreadSnapshot) → ExternalRef`, `parse_inbound(Delivery) → [InboundOp { thread, op: reply \| resolve \| reopen, author, body }]`. Registry `CommentSyncs`. Targets per project in `p_comments.sync_targets`; state per thread and target in `p_comments.sync_refs`. Publishing is a debounced job (30 s per target), retried by H02. |
| 13 | **Pull requests (`commentsync-vcs`).** One **summary comment** per pull request and project (marker `<!-- ever-comments:<project id> -->`, H12's `upsert_pr_comment`; separate from H12's preview comment): a task list of open threads — number, page, first line, author, a link `…?ever-thread=<id>` that opens the preview at the element — and a count of resolved ones. Never a `team` thread, a screenshot or an email. |
| 14 | **From the host back to One.** Commands as whole-body comments (H08's normalised `commented` action): `/ever resolve <n>`, `/ever reopen <n>`, `/ever reply <n> <text>`. Where the host sends comment-edit events (GitHub, GitLab, Gitea/Forgejo) a ticked or unticked box in the summary comment resolves or reopens (new normalised action `comment_edited`, only for comments that carry our marker). The actor must have write permission on the repository; a linked identity makes them the One member, otherwise the comment is shown as `external` with their host login. |
| 15 | **Chat (`commentsync-chat`).** A target names an H17 chat channel. A new thread is one message; replies and state changes use H17's `group_key`, so they thread where the chat kind supports it. Inbound replies in v1 for the kinds that offer a signed callback (`slack`, `mattermost`): `POST /v1/comments/inbound/{target}` verifies the signature and maps the author by email; other kinds are outbound only (Q-H57-5). |
| 16 | **Work items (`commentsync-webhook`).** `comments.threads.link { thread }` (or the rule `link: always`) posts `ever.thread.v1` to an H36 webhook endpoint with a Standard Webhooks signature; the answer `{ key, url }` is stored as the thread's work-item link. The tracker reports back to `POST /v1/comments/links/{token}` (`resolved`, `reopened`, `comment`). |
| 17 | **No loops, no duplicates.** Everything One publishes carries `ever:<comment id>`; an inbound item with our marker is dropped. An inbound op is keyed by the host's delivery id. Resolving on one side publishes to the others once. |

### 3.4 The toolbar

| # | Decision |
|---|---|
| 18 | **Three ways onto a page.** (a) H54's director stage `inject` adds the loader for kinds `site` and Zero apps, and for any resource with `toolbar.inject: true`. (b) A hand-written tag `<script defer src="/_ever/toolbar.js"></script>` for everything else. (c) A browser extension (last phase). Default: on in `preview` environments, off elsewhere; `toolbar.production: off \| members` per project. |
| 19 | **Never on public traffic.** The director injects only when the request carries a valid toolbar session; without one the response is byte for byte the origin's. The hand-written loader does nothing, and makes no request, unless the marker cookie `ever_tb=1` is present. Every `/_ever/toolbar/api/*` call needs the session. |
| 20 | **Sessions.** `__ever_tb` (signed with decision 3's key; `HttpOnly`, `Secure`, `SameSite=Lax`, host-only, 12 hours) names the environment, the holder (member or guest), the tools allowed and the expiry. Three ways to get one: a **member** who passed H41's `sso` (or H06's `platform` gate) on the host: the loader calls `/_ever/toolbar/session` and One issues it if they hold `toolbar:use`; a **guest** whose share link grants `comment` (comment tool only); on **production**, a one-use link from the console (`toolbar.sessions.mint`, 5 minutes) with `?ever-toolbar=<token>`, which the edge turns into the cookie and removes. |
| 21 | **Same origin only.** Everything is under `/_ever/toolbar/*` on the app's own host: `toolbar.js` (loader), `app.<hash>.js` (immutable), `session`, `api/*`. Director stage `collab` (through `EdgeParts`) serves the files from the agent's bundle and forwards `api/*` to One (`/v1/toolbar/edge/*`) with the node's own mTLS identity and the session token; One verifies the token again and authorises every call as that member or guest. While One is unreachable the toolbar says so and keeps drafts in memory. |
| 22 | **Tools.** *Comments* (comment mode, thread list, detached threads). *Share* (decision 28). *Switch*: on a preview its earlier deployments, the project's other open previews and the template environment; on production H40's release URLs for holders of `traffic:read`, and "pin me to this release" (`traffic.overrides.mint`) for holders of `traffic:deploy`. *Flags* (decision 23). *Layout shifts*, *Interaction*, *Accessibility* (decision 24). *Social card*: the page's title, description and open-graph tags rendered as link cards, with missing tags named. *Draft mode* (decision 37). *Request*: release, cache word, trace id and "open logs" / "open trace" / "trace my session" (H54 decision 18's trace token). *Review* (decision 31). A guest sees Comments only. |
| 23 | **Flags: view and local overrides.** The panel lists the environment's `flag-set` (H44) with the variant each flag gave on this page (the SDK records evaluations in `window.ever.flags`). An override is a signed token (`toolbar.flags.override`, ≤ 24 h, the holder, flag → variant) in cookie `__ever_flags`; H44's SDK passes it to the gateway, which checks the signature and that the variant is declared, then answers with it for that request only. Needs `toolbar:flags`; audited; shareable as a link to people who may hold a session. |
| 24 | **Checks run in the page.** Layout shifts: `layout-shift` entries, the shifted elements outlined, the running score. Interaction: Event Timing entries, the slowest interactions with their targets. Accessibility: our own set of 30 rules (text alternatives, names of controls and links, labels, contrast, language, heading order, landmarks, duplicate ids, focus order, ARIA validity); the common open-source engine is MPL-2.0 and is not bundled (Q-H57-3). Any finding becomes a thread with one click. |
| 25 | **Its own budget.** Loader ≤ 3 KiB compressed, runs after `load` in idle time, ≤ 5 ms of main-thread time before the first interaction. Bundle ≤ 90 KiB compressed, fetched on first open. A fixed overlay in a closed shadow root: no layout shift, no style leak. No third-party request. Its own entries are left out of H54's real-user numbers. Keyboard: `c` comment mode, `Esc` leaves; everything reachable by keyboard; honours reduced motion; hidden in print. |
| 26 | **Content security policy.** Needs `script-src` to allow `'self'` or the response's nonce (copied by `inject`), and `connect-src 'self'`. Styles use constructable stylesheets, so `style-src` is not involved. Screenshots need `img-src blob:`; without it comments work without screenshots. Trusted Types: the bundle registers policy `ever-toolbar`. A policy that forbids the loader means no toolbar: counted (`toolbar_blocked_total{reason}`), and the console page names the directive to add. |
| 27 | **Later: the browser extension.** It loads the same bundle on hosts of the member's workspaces (`toolbar.hosts`), for strict policies and for production without injection; it uses the same `/_ever/toolbar/*` endpoints and sessions. Contract only in v1. |

### 3.5 Share links and guests

| # | Decision |
|---|---|
| 28 | **A share link is H41's token plus grants.** `sharing.links.create { preview \| resource \| environment, path_prefix?, hours: 24 (1–720), max_visitors?, permission: view \| comment, draft: false, verify_email: true, invite[] }` creates the token through slot `ShareTokens` (H41: `create`, `revoke`, `describe`) and stores `p_sharing.links` with the grants. H41 decides who gets in; `sharing` decides what a holder may do. `invite[]` mails one link per address (`max_visitors: 1`). A **guest** (`p_sharing.guests`) is a name and an email (sealed; a hash for lookups), confirmed by a six-digit code (10 minutes, five tries) before the first comment. A guest is not a member, takes no seat and has no console; rights: read `all` threads in scope, comment, react, resolve their own threads; 20 comments per hour; 50 guests per link. Writes run as system principal `sharing` with `on_behalf_of: gst_…`. |
| 29 | **Access requests.** H41's `403` page offers "Request access": `sharing.requests.create` (a signed-in non-member, or an email with a code) notifies holders of `sharing:create` (`share.access_requested`). Approving creates an email-bound link (7 days) or a `guest` membership with a `viewer` binding (H23), as the approver chooses. |
| 30 | **Revocation, expiry, audit.** `sharing.links.revoke` revokes the token (it reaches nodes within H41's bound) and ends its guest sessions; a destroyed preview voids its links. The list shows visitors and last use. Audit entries (source `share:<link id>`): create, revoke, first open per visitor (anonymised address), guest confirmation, request decisions, every guest write. |

### 3.6 Review and sign-off

| # | Decision |
|---|---|
| 31 | **A review** (`p_reviews.reviews`) is asked of a preview or of a deployment: `{ label (for example design, content, qa), reviewers[] (members, groups, guests by email), required: all \| <n>, checklist?, due? }`. Project rules `reviews.rules[] { label, reviewers, required, checklist, auto: on_preview_ready \| manual }` create them. Each reviewer is `pending`, `approved`, `changes_requested` or `commented`. |
| 32 | **An approval is for a commit.** It records the commit and release reviewed. A new release of the preview makes it `stale` (default); `reviews.keep_when_unchanged[]` (path globs) keeps it when the new commits touch none of them. `require_resolved: true` (default) keeps the review `pending` while it has open threads. |
| 33 | **Checklists.** `p_reviews.templates { name, items[] { text, required } }`; a reviewer ticks items in the toolbar or console; required items must be ticked to approve. Three templates ship: design, content, release. |
| 34 | **A check on the source host.** `set_commit_status` (H12) with context `ever/review/<label>`: `pending`, `success`, `failure` (changes requested), linking to the review. A branch rule on the host can require it, and H49's source-check gate reads it back. |
| 35 | **A gate for deployments.** Slot `ReviewStates` (`state(project, commit, label) → none \| pending \| approved \| changes_requested \| stale`). `reviews` is a provider of H49's `DeployHolds`: `deploy.gates.reviews[] { label, environments[] }` answers `Wait` until the commit being deployed is `approved`, so "design approved" holds a promotion and `gates.explain` names it. H49 flows get step kind `review` (asks, waits, resumes on approval, fails on changes requested). H23 rules may use condition attribute `review.<label>`, so H10's approvals hook can require it. |
| 36 | **Events** (category `collaboration`): `review.requested` (to reviewers), `review.approved`, `review.changes_requested`, `review.stale` (to the requester). |

### 3.7 Draft content mode

| # | Decision |
|---|---|
| 37 | **A signed cookie.** `__ever_draft = v1.<environment>.<expiry>.<holder>.<key id>.<signature>` (decision 3's key; `HttpOnly`, `Secure`, `SameSite=Lax`; 8 hours, at most 24). `drafts.enable { environment \| resource }` returns a one-use URL `?ever-draft=<token>`; the edge sets the cookie and removes the parameter. The toolbar's toggle and `drafts.disable` clear it. |
| 38 | **What the edge does** (module `edge::draft`): verifies the cookie offline; on success adds request header `X-Ever-Draft: 1`, skips every cache (the cookie joins H39's `bypass_cookies[]`; `X-Ever-Cache: BYPASS`) and makes the response `Cache-Control: private, no-store` with `X-Robots-Tag: noindex`. It **removes** `X-Ever-Draft` from every client request, so its presence at the app is the proof. A bad or expired cookie is ignored and counted. |
| 39 | **The contract for frameworks.** An app renders unpublished content only when `X-Ever-Draft: 1` is present. An app that wants its own proof verifies the cookie with `EVER_ONE_DRAFT_KEYS` (public keys, H09 reserved variable). H42's adapters map the header to each framework's own draft switch; **Ever Zero** reads unpublished content when it is set (requirement Z7, §11). Draft mode never changes which release serves. |
| 40 | **Who may enable it.** `drafts:enable` on the environment (in presets `developer` and above; a binding gives it to an editor who holds nothing else). A share link with `draft: true` gives it to that link's holders. Each enable is audited; `p_drafts.sessions` lists and revokes them. |

### 3.8 Project activity feed

| # | Decision |
|---|---|
| 41 | **One feed per project** (`p_activity.items`, monthly partitions, 400 days): `{ kind, verb, actor (member, guest, agent, system), title, allow-listed detail, environment?, resource?, subject ids, group_key, occurred_at }`, written by one durable consumer of outbox events: deployments, promotions and rollbacks (H10), previews (H12), comments and reviews (this spec), applied change sets with their titles (H48, H52), incidents — alerts firing and resolved, uptime down and up (H16), new and regressed issues (H54) —, traffic changes (H40), database failovers (H14), members and bindings (H23). It is the readable story of a project; the audit log (H23) and the per-resource events timeline (H16) stay what they are. |
| 42 | **Coalescing, filters, subscriptions.** Items with one `group_key` inside 10 minutes fold into one ("Dana deployed `web` 4 times"). Filters: kind, actor, environment, resource, time. A reader sees only items of environments they may read (`visible`, H23). `activity.subscriptions` (per account: project, filter, `instant \| daily \| weekly`) deliver through H17. Live on topic `activity:<workspace>`. |
| 43 | **Presence, last phase.** Who is viewing a preview: the existing `collaboration` plugin gains room kind `preview:<id>`; the toolbar joins through `/_ever/toolbar/presence`. Avatars only, no cursors, members only. |

### 3.9 Storage, retention, export, deletion, quotas

| # | Decision |
|---|---|
| 44 | **Retention.** Threads and comments live as long as the project. Screenshots and snippets of a resolved thread are deleted after 90 days (`comments.keep_captures_days`); those of a destroyed preview's detached threads after 30. Feed items 400 days. Guest records 30 days after their last link ends. |
| 45 | **Export and deletion.** `comments.export { project }` writes JSON (threads, comments, reviews) and the captured objects as one archive through the `storage` contract (also part of H37's project export). An author deletes their own comment; `comments:manage` deletes any thread. `sharing.guests.erase { guest }` removes name and email everywhere and leaves the comments as "former guest". Deleting a project removes all of it, objects included. |
| 46 | **Quotas** (H24, no meter): open threads per project 200 / 2,000 / 20,000; captured objects 1 / 20 / 200 GiB per workspace; sync targets per project 2 / 10 / 50; share links are H41's quota; reviews and feed items are not limited. |

### 3.10 Surfaces (constitution IX)

47. **Permissions:** `comments:read|write|manage`, `toolbar:use|flags|manage`, `sharing:read|create|manage`,
    `reviews:read|request|review|manage`, `drafts:enable|manage`, `activity:read`. Viewers hold the `:read` tokens,
    `comments:write` and `toolbar:use`.
48. **Actions**, each on REST, CLI, MCP and console:
    `comments.threads.list|get|create|reply|resolve|reopen|react|assign|set_visibility|link|fix|delete`,
    `comments.export`, `comments.sync.targets.list|set|test`; `toolbar.settings.get|set`,
    `toolbar.sessions.mint|list|revoke`, `toolbar.flags.override`, `toolbar.hosts`;
    `sharing.links.list|create|revoke`, `sharing.requests.list|create|decide`, `sharing.guests.list|erase`;
    `reviews.list|get|request|approve|request_changes|dismiss|rules.set|templates.list|templates.set`;
    `drafts.enable|disable|sessions.list|sessions.revoke`; `activity.list|subscriptions.list|subscriptions.set`. REST
    under `/v1/<plugin id>/…`. CLI: `ever-one comments list|show|reply|resolve|fix|export`, `ever-one share
    create|list|revoke`, `ever-one review request|approve|status`, `ever-one draft on|off`, `ever-one activity`.
    Topics `comments:<workspace>`, `reviews:<workspace>`, `activity:<workspace>` with allow-listed fields (ids,
    numbers, states; never a body).

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `crates/contracts/comment-sync` | T1 | new: `CommentSync`, `CommentSyncs`, `ThreadSnapshot`, `InboundOp`, conformance scenarios |
| `crates/contracts/edge` | T1 | modules `collab` (session token, stage `collab`, fragment `toolbar`) and `draft` (token, header rules); additive |
| `crates/contracts/{deploy,vcs,notify,bindings,node-proto}` | T1 | slots `ReviewStates`, `ShareTokens`, `ThreadContexts`; normalised action `comment_edited`; category `collaboration`; flag override context; command `collab.apply` |
| `crates/plugins/{comments,toolbar,sharing,reviews,drafts,activity}` | T4 | new plugins (schemas `p_<id>`) |
| `crates/plugins/{commentsync-vcs,commentsync-chat,commentsync-webhook,commentsync-fake}` | T4 | new providers |
| `crates/plugins/collaboration` | T4 | room kind `preview:<id>` (last phase) |
| `ever-one director`, agent | — | stage `collab`; the toolbar bundle shipped with the agent release |
| `packages/toolbar` | — | new: the loader and the SolidJS toolbar bundle (no dependency on the console shell) |
| `packages/plugins/{comments,sharing,reviews,drafts,activity}` | — | console pages of §5 |

## 5. Surfaces

Console: a **Comments** tab on a preview and on a resource (threads by page, detached, resolved; reply and resolve
without opening the page); a **Share** button on previews and environments (links, guests, requests); a **Review**
card on the preview and the deployment page (reviewers, checklist, state, the gate it feeds); project **Activity**
(the feed; H25's resource Activity tab stays H23's audit rows); project settings for sync targets, toolbar, review
rules and draft sessions.

## 6. Acceptance criteria

- **A-H57-1** With the six plugins off, H12's comment and status, H41's share links and the `collaboration` presence
  tests behave unchanged.
- **A-H57-2** A thread is found by its selector after a redeploy that changes unrelated markup, by its text quote
  after the hook is removed, and is listed as detached after the element is removed (three fixtures).
- **A-H57-3** A mention notifies exactly the mentioned members who can see the project; a `team` thread reaches no
  guest, pull request or chat channel (planted thread; control: an `all` thread does).
- **A-H57-4** A capture blanks password fields and `data-ever-redact` elements, is ≤ 500 KiB and is an object, not a
  database value; with captures off nothing is uploaded (control).
- **A-H57-5** Pull-request sync on the four hosts: one summary comment after 20 thread changes; a link opens the
  thread; `/ever resolve`, `/ever reply` and, where supported, a ticked box change the thread within 10 s; a read-only
  account is ignored; One's own writes cause no loop.
- **A-H57-6** Chat: a thread is one message and its replies thread; a signed inbound reply becomes a comment; a forged
  signature is refused. Work items: the signed delivery arrives, the returned link is shown, an inbound `resolved`
  resolves.
- **A-H57-7** For a request without a session the response with injection on is byte-identical to the origin's
  (control: with a session the loader is there); production without `toolbar.production` never injects; the
  hand-written loader makes no request without the marker cookie.
- **A-H57-8** Sessions: a member gets one through H41's identity; a guest gets the comment tool only; a forged,
  expired or other-environment cookie is refused at the edge and again at One; a production link works once.
- **A-H57-9** CI size check: loader ≤ 3 KiB and bundle ≤ 90 KiB compressed; lab run: ≤ 5 ms main-thread time before
  interaction, zero layout shift, zero third-party requests.
- **A-H57-10** Policy matrix: nonce policy works through the copied nonce; `'self'` works; a policy with neither shows
  no toolbar and is counted; without `blob:` comments work without captures; enforced Trusted Types work.
- **A-H57-11** A flag override changes only the browser that holds it (second browser as control), accepts declared
  variants only, is audited; a forged or expired token is ignored by the gateway.
- **A-H57-12** The switcher lists only what the viewer may open; minting an override needs `traffic:deploy` (a viewer
  is refused); each of the 30 accessibility rules passes one positive and one negative fixture; the layout and
  interaction tools flag their planted defects.
- **A-H57-13** Share links: `comment` lets a confirmed guest comment, `view` refuses writes; expired, revoked and
  forged links are refused within H41's bound; `max_visitors` holds; every guest write has an audit row.
- **A-H57-14** Erasing a guest removes name and email from every table, object and export and keeps the comments as
  "former guest".
- **A-H57-15** Reviews: an approval names its commit; a new release makes it `stale` unless only unlisted paths
  changed; a required checklist item blocks approval; open threads keep it `pending`.
- **A-H57-16** The gate: with a `design` rule a promotion waits and `gates.explain` names the review; approval lets it
  go; an H23 rule on `review.design` and a flow step `review` behave the same; without `reviews` H10 behaves as
  before.
- **A-H57-17** The commit check `ever/review/<label>` follows the review on the four hosts.
- **A-H57-18** Draft mode: a valid cookie puts `X-Ever-Draft: 1` on the request, the response is never stored and says
  `no-store`; a client-sent header is removed (planted); a forged or expired cookie is ignored; the Zero and container
  fixtures render drafts; a person without `drafts:enable` is refused.
- **A-H57-19** The feed shows the scripted sequence in order, coalesced as decision 42 says, with allow-listed fields
  only; a reader without access to an environment sees none of its items; a subscription delivers through
  `notify-fake`.
- **A-H57-20** "Fix with an agent" starts a run only for a holder of `agents:run`, hands the thread over as data and
  posts the preview link; a guest's comment starts nothing.
- **A-H57-21** Retention and deletion follow decisions 44 and 45 under the fake clock; deleting a project leaves no
  thread, object or guest record (storage scan with a control); an export imports again.
- **A-H57-22** Every action answers on REST, CLI and MCP; events and topics carry allow-listed fields only (planted
  body).

## 8. Not in this spec

Previews, their URLs, the preview comment and status (H12); protection policies and the share token itself (H41);
release URLs and overrides (H40); flag definitions and evaluation (H44); traces, logs and real-user numbers (H54);
approval rules, roles and the audit log (H23); flows and gates as such (H49); the agent run (H45, H52); channels and
delivery (H17); edit mode that links elements to a content system, video or voice notes, design-file overlays and
visual diff of two releases (later).

## 9. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H57-1 | Plugin ids beside `collaboration` (console presence) | Six ids of their own; the presence plugin stays and serves decision 43 later. |
| Q-H57-2 | Where screenshots and snippets live (constitution III) | Objects through the installation's `storage` contract under the workspace prefix; a workspace may name its own bucket; off per project. |
| Q-H57-3 | Accessibility engine | Our own 30 rules; the common engine is MPL-2.0 and is neither linked nor bundled. |
| Q-H57-4 | Screenshot by screen capture or by DOM serialisation | DOM serialisation (no prompt); its limits (cross-origin images, canvas) are accepted; a file can be attached instead. |
| Q-H57-5 | Chat kinds that accept replies | `slack` and `mattermost` in v1; the rest are outbound only. |
| Q-H57-6 | One summary comment, or a pull-request comment per thread | One summary comment with links and commands; no per-thread mirroring in v1. |
| Q-H57-7 | Open threads after a merge to production | They follow it, for members only; never to the public. |
| Q-H57-8 | A guest confirming an email | Required by default; a link may waive it. |
| Q-H57-9 | An approval after a new release | Stale, unless `keep_when_unchanged[]` matches. |
| Q-H57-10 | The toolbar on production | Off; a project may allow it for members; the public never gets it. |
| Q-H57-11 | How an app trusts draft mode | The edge-verified header; verifying the cookie with the public keys is optional. |
| Q-H57-12 | Edit mode (click an element, open its entry in a content system) | Not in v1; `data-ever-id` (Z8) keeps the door open. |
| Q-H57-13 | Billing of guests | No seat and no meter; limits per link. |

## 10. Constitution check

I (six plugins; `CommentSync` has three real providers and a fake; `ReviewStates`, `ShareTokens`, `ThreadContexts`,
`DeployHolds` are slots; no sibling edge; `collaboration` untouched) ✓ · II (own toolbar code in SolidJS, MIT; no MPL
engine; RustCrypto for signatures) ✓ · III (records name content by address; captures are objects, optional, with
retention; guest email sealed; no secret in any notice or pull-request comment) ✓ · IV (every state change through the
outbox; the toolbar reads live through One) ✓ · V (A-H57-9; the director adds nothing to requests without a session) ✓
· VI ✓ · VII (a control for every absence) ✓ · VIII (all of it works on one node with no service of ours; chat and
tracker sync are optional providers) ✓ · IX (decision 48; agents read and resolve comments) ✓ · X (H12's comment,
H41's links and presence keep working) ✓ · XI (console pages in the shell; the toolbar follows the kit's tokens) ✓ ·
XII (stale, detached and sampled states are shown as such) ✓ · XIII (D-H0) ✓.

## 11. Additions to other specs

| Spec | Added |
|---|---|
| H04, H05 | node command `collab.apply` (public keys, toolbar and draft settings); the toolbar bundle ships with the agent release |
| H06 | reserved paths `/_ever/toolbar/*`; parameters `ever-toolbar`, `ever-draft`, `ever-thread` turned into cookies or passed on; `X-Ever-Draft` removed from client requests |
| H08 | normalised `commented` action also for `/ever resolve\|reopen\|reply`; new normalised action `comment_edited` for comments carrying a `ever-comments` marker |
| H10, H25 | a review card on the deployment page; the project Activity page is `activity`'s; Comments and Share on preview pages |
| H12 | the summary comment beside the preview comment; destroying a preview voids its links and detaches its threads |
| H17 | category `collaboration` with the events of decisions 9, 29 and 36; an optional signed callback on chat kinds `slack` and `mattermost` |
| H23 | condition attribute `review.<label>`; audit source `share:<link id>` with `on_behalf_of`; the tokens of decision 47 in the presets |
| H24, H36, H37 | the quotas of decision 46; the actions in the matrix and webhook types `comment.*`, `review.*`; comments in the project export |
| H39 | `__ever_draft` joins `bypass_cookies[]` when drafts are on; draft responses are never stored |
| H40 | director stage `collab`; `traffic.overrides.mint` reachable from the toolbar for its holders |
| H41 | slot `ShareTokens` (`create`, `revoke`, `describe`); the verified identity is handed to stage `collab`; the `403` page posts access requests to `sharing` |
| H42 | adapters map `X-Ever-Draft` to the framework's draft switch; Zero requirements **Z7** (render unpublished content on `X-Ever-Draft: 1`) and **Z8** (emit `data-ever-id` on components in preview builds) |
| H44 | the gateway honours a signed flag override for one request; the SDK passes cookie `__ever_flags` and records evaluations in `window.ever.flags` |
| H45, H52 | `AgentRuns::start` takes a thread context; comments with origin `agent` |
| H48, H49 | applied change sets carry a title for the feed; `reviews` as a `DeployHolds` provider; flow step kind `review`; `gates.explain` lists reviews |
| H54 | fragment `toolbar` in stage `inject`; `Server-Timing: ever-trace` for toolbar sessions; the trace token accepted from cookie `__ever_trace`; issue events in the feed |
