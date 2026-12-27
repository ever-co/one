# Spec H25: Console UX for hosting — information architecture, project canvas, resource pages, onboarding, live status

**Parents:** [H01](../022-resource-model/spec.md) (the resource header, resource and environment pages),
[H02](../023-durable-programs/spec.md) decision 14 (program timeline), [H03](../024-compute-targets/spec.md) (Targets
page, plan preview), every earlier hosting spec's console surface, [target architecture](../hosting/01-target-architecture.md) §11;
the rule that UI quality comes first: light and dark themes, measured with Lighthouse (target 100 %).

---

## 1. What this adds

| Piece | Where |
|---|---|
| **The hosting information architecture**: navigation, stable URLs, the page inventory | `packages/shell`, frontend plugins |
| **The project canvas**: one environment's resources and their real links, editable layout | `packages/plugins/resources`; `GET /v1/resources/graph`; `p_resources.canvas_layouts` |
| **The resource page shell**: tabs and actions contributed by kind and feature plugins | new plugin-host regions `resourceTabs`, `resourceActions` |
| **First-deploy onboarding** under a minute, and a derived checklist | `packages/plugins/resources` |
| **Command palette for hosting**: jump, act, create, paste an id, shortcuts | `commands`/`commandSearch`; new `search` documents; `ObjectResolvers` slot |
| **Live status everywhere**: one status vocabulary, converging, activity centre, toasts | `@ever-one/ui` (`StatusChip`, `ActivityCenter`) |
| **Empty states** with a first action on every hosting list | `@ever-one/ui` `EmptyState` + copy per page |
| **Mobile layout** and an installable app (PWA) | `packages/shell`, `apps/app` (manifest, service worker) |
| **Shared components**: `TimeChart`, `CodeEditor`, `LogView`, `CopyAsCli`, `PlanPreview`, `ConfirmByName` | `packages/kit/ui` |

## 2. User scenarios

1. **Signed in to a running URL in under a minute (P1).** A new user on Hobby clicks "Deploy something", picks Image,
   pastes `ghcr.io/ever-co/hello`, attaches a server with the shown one-line command (already done in a warm test) and
   presses Deploy; a progress view shows pull → start → healthy → route → certificate and the URL answers.
   *Test:* e2e on `node-sandbox` with a warm image cache; p50 ≤ 60 s, p95 ≤ 90 s from the click; ≤ 3 screens, ≤ 4
   inputs.
2. **The canvas explains a project (P1).** `shop/production` shows `www.shop.com` → `web` → `db` and `cache`, the volume
   `uploads` on `web`, the job `nightly` on `web`; `db` turns red when it goes down; dragging from `worker` to `db`
   creates a real `DATABASE_URL` reference. *Test:* graph equals the backend graph; the reference exists (H09).
3. **A resource page has the tabs its kind needs (P1).** A database shows Overview, Metrics, Logs, Backups, Terminal,
   Settings, but no Builds or Networking routes tab; a member without `console:exec` does not see Terminal (the API
   still refuses). *Test:* registry and permission matrix.
4. **The palette does it (P1).** Ctrl/Cmd+K → "web prod" → `shop/production/web`; on that page "Rollback" is offered and
   asks to confirm; pasting `res_01j…` opens it. *Test:* keyboard-only e2e.
5. **Live everywhere (P1).** A deploy started from the CLI shows up within 2 s on the canvas, the resource page, the
   activity centre and the deployments list; with the stream cut, each page says "as of 14:02". *Test:* e2e.
6. **On a phone (P2).** At 390 × 844 the user sees a bottom bar, opens a failing resource from Alerts, reads its logs
   with wrap and follow, and rolls back from a bottom sheet. *Test:* viewport e2e, axe, touch-target lint.

## 3. Decisions

### 3.1 Information architecture

1. **Navigation** (plugin `nav` items, constitution I): *workspace* — Overview, Projects, Resources (all projects,
   filterable by kind), Targets (servers, clusters, pools), Catalog (H22), Domains, Observability (alerts, uptime,
   dashboards, fleet: H16), Activity; *project* — Canvas (landing of `app` projects), Resources, Environments,
   Deployments, Builds, Logs, Metrics, Domains, Variables (H09), Previews (H12), Jobs (H19), Settings; *team* — Members,
   Roles (H23), Billing & usage (H24), Notifications (H17), Webhooks, Registry, Console policies (H18); *account* —
   Profile, Notifications, Devices, CLI. Zero projects keep their landing (`project.tsx`) and gain the Canvas when they
   have resources.
2. **Stable URLs** (R11): `/projects/:p` (landing), `/projects/:p/canvas?env=`, `/projects/:p/env/:env/r/:name/:tab?`
   (human, resolves to `res_…`), `/r/:resourceId/:tab?` (permalink), `/targets`, `/targets/:id`, `/activity`,
   `/observe/{alerts,uptime,dashboards,fleet}`, `/team/usage`. Tabs, filters and time ranges live in the URL so every
   view can be shared; an unknown tab falls back to Overview.
3. **Page inventory** (each page's content belongs to its spec; this spec owns placement, shell and patterns):

| Page | Owner plugin (spec) | Page | Owner plugin (spec) |
|---|---|---|---|
| Overview, Resources, Canvas, Environments, onboarding | `resources` (H01, H25) | Targets, server and cluster pages, fleet | `compute` (H03, H04, H07), `observe` (H16) |
| Deployments, Activity | `deployments` (H10, H25) | Builds | `builds` (H11) |
| Logs tab and page | `logs` (H16) | Metrics, Events, Alerts, Uptime, dashboards | `observe` (H16) |
| Networking tab, Domains | `domains` (H06) | Variables tab | H09's plugin |
| Volumes, Backups tabs | H13, H15 plugins | Jobs tab | H19's plugin |
| Terminal, Files tabs, policies | `console` (H18) | Catalog | H22's plugin |
| Notifications (team, account) | `notifications` (H17) | Billing & usage | `billing` (H24) |
| Roles, audit, Activity tab | H23's plugin | Previews | H12's plugin |

### 3.2 The project canvas

4. **Model:** nodes = the resources of one environment (kind icon, name, `StatusChip`, ready/desired replicas, target
   chip, URL); stacks render their processes inside; route domains and volumes are nodes too. Edges are typed and
   **derived from resource specs**, never drawn by hand: `references` (H09 resource references), `routes` (domain →
   resource, H06), `mounts` (volume → process, H13), `depends_on` (H01 workload), `runs` (job → resource, H19),
   `backs_up` (policy → database or volume, H15). `GET /v1/resources/graph?project=&environment=` returns nodes and
   edges; each kind registration gains `edges(spec) -> Vec<Edge>` (H01 `KindRegistration`, additive).
5. **Layout:** automatic layered layout left to right (domains → apps → data) by dagre (MIT); positions the team drags
   are saved per (project, environment) in `p_resources.canvas_layouts` (≤ 500 nodes, last writer wins, `updated_by`)
   and shared by the team; new resources are placed next to their linked neighbours.
6. **Rendering:** SVG with Solid, no canvas library; pan and zoom (wheel, pinch), fit to screen, a minimap from 50
   nodes, virtualised above 200. Keyboard: Tab/arrow keys move along edges, Enter opens, `n` new, `/` filter, `+`/`-`
   zoom. The same data as a `role="tree"` list is one toggle away and is the default on phones (accessibility).
7. **Interactions:** click → side sheet (status, URL, current release, replicas, CPU and memory sparklines, recent
   events, Deploy/Restart/Logs/Terminal); Enter or double-click → the resource page; dragging an edge handle from an app
   to a database opens H09's reference dialog prefilled (`DATABASE_URL = ${{ db.url }}`); the "+" menu offers Git
   repository, Image, Database, Catalog service, Job, Volume, Import (Compose or manifest); multi-select → restart,
   redeploy, delete (typed confirmation).
8. **Compare environments:** a diff mode lists resources present in one environment and not the other and differing
   images, sizes and replica counts, with H10's promote action on each row.
9. **Live:** status from topic `resources`; an edge pulses while its source deploys (static when reduced motion is on);
   failed resources get a red ring; the "as of" banner when the stream is down.

### 3.3 The resource page

10. **Shell:** H01's resource header (name, kind icon, environment chip, phase, converging indicator) + an actions bar +
    tabs. New plugin-host regions: `resourceTabs: { id, label, kinds: string[] | "*", order, component, permission?,
    when?(resource) }` and `resourceActions: { id, label, kinds, order, run | href, permission?, destructive? }`. Order:
    Overview 10, Deployments 20, Builds 25, Logs 30, Metrics 40, Events 45 (H16), Activity 48 (H23's audit rows),
    Networking 50, Variables 60, Volumes 70, Backups 75, Jobs 80, Terminal 90, Files 95, Settings 100.
11. **Overview tab:** phase with conditions and reasons (H01), processes (ready/desired, restarts, last exit: H05
    observed state), URLs (generated and custom, copy), the current release (digest, commit, who, when) with Rollback,
    probes, mini charts (CPU, memory, requests: H16), the last 5 events, the active program's timeline (H02), links to
    Logs and Terminal.
12. **Settings tab** sections: Source (H08), Build (H11), Deploy strategy (H10), Placement and size with a price preview
    at cost from H24's catalogue, Scaling, Health checks, Danger zone (move, delete with typed name and the export offer
    of H01 decision 11).
13. **Risky changes** show H03's plan as a `PlanPreview` ("restarts 3 processes, detaches volume `data`") before apply;
    destructive actions on protected environments use `ConfirmByName`.
13a. **Deleting data:** every action that deletes data (a resource holding volumes or databases, a volume, a
    backup, an environment, a project) asks for the typed name through `ConfirmByName` in every environment, and the
    CLI and MCP require the same name as `--confirm <name>` / `confirm` input. A resource or environment flag
    `prevent_destroy` (enforced by `resources` on every surface, H01 envelope, additive; on by default for data-bearing
    resources in protected environments) refuses deletion with `prevent_destroy_set` until a holder of `delete` on
    that scope clears it, audited.
13b. **Icons and descriptions:** a resource shows the icon and one-line description its source declares
    (an H22 template's `logo` and `summary`, an Ever App's `icon` and `tagline`, an App manifest's own fields), else its
    kind's icon, on cards, the canvas, lists and the palette, so templates, Ever Apps and plain resources look alike.
14. **Copy as CLI / API** on every action form: the action name and JSON input as `ever-one call <action> '<json>'` and
    as a `curl` request — the four surfaces of constitution IX made visible.

### 3.4 Onboarding

15. **Flow:** the empty workspace *is* the onboarding: "Deploy something" with Image, Git repository, Template,
    Database, Import. Target step: a healthy target is preselected; with none, "Attach a server" (H04 paste command with
    live progress), "Connect a cluster" (H07) or, when a platform target is offered to the workspace (H03 decision 6) and
    the tier allows it (H24), "Use Ever-managed capacity". One form: name (derived from the source), environment
    (`production` for the first project), port (from the image's `EXPOSE`, H05). A project `my-first-project` is created
    when none exists. Progress shows the rollout program's steps; the URL appears as soon as it routes.
16. **Budget:** p50 ≤ 60 s and p95 ≤ 90 s from Deploy to a 200 on the URL with a ≤ 100 MB image on a warm node; ≤ 3
    screens and ≤ 4 inputs. Hobby includes one BYO server (H24 Q-H24-5), so no card is needed.
17. **Checklist** on Overview, **derived from facts** (never stored, R32 style), dismissible per account: attach a
    target, deploy a resource, add a domain, add a database, invite a teammate, add a notification channel.

### 3.5 Command palette

18. **Entries:** (a) jump to projects, environments, resources (`project/env/resource`), targets, servers, domains,
    databases and alerts by name — the `search` consumer indexes `resources.*`, `targets.*`, `servers.*` events (names
    and slugs only, constitution III); (b) context actions on a resource page (Deploy, Restart, Rollback to previous,
    Open logs, Open terminal, Scale…, Copy URL), filtered by permission, destructive ones confirmed; (c) create flows
    that walk project → environment → kind → source → target as palette pages; (d) a pasted id (`res_`, `tgt_`, `rel_`,
    `dep_`, `prg_`, `srv_`, `env_` …) resolves through `GET /v1/resources/objects/{id}`, served by an `ObjectResolvers`
    slot in `crates/contracts/resources` that each plugin fills for its prefixes (404 when the caller cannot read it);
    (e) 20 recent items per account (local storage); (f) shortcuts `g o`, `g p`, `g r`, `g t`, `g a`, `?` (sheet), `/`
    (list filter).
19. **Speed:** the local list opens in ≤ 50 ms; server results in ≤ 300 ms p95 on the seeded corpus.

### 3.6 Live status

20. **One vocabulary:** `StatusChip` maps every hosting state — resource phases (H01 decision 10), target health (H03),
    deployment and build states (H10, H11), alert and uptime states (H16) — to six tones (neutral, info, progress,
    success, warning, danger) with a text label and an icon, never colour alone; a lint forbids phase colours outside
    `StatusChip`.
21. **Converging:** while `generation ≠ observed_generation` the chip shows "converging" and the active program step.
22. **Activity centre** (`headerActions`): running and waiting programs and deployments of the workspace with a count
    badge, the last 20 finished with outcomes; live on topics `programs` and `deployments`.
23. **Feedback:** a toast when an action the person started finishes, on any page; the tab title gains `(1)` and the
    favicon a dot when a watched deploy fails.
24. **Lists and pages subscribe** to their topics (constitution IV); with the stream down they say "as of {time}" and
    dim stale values. Presence shows who else is on a resource page, and a settings section warns "Alice is editing
    variables".

### 3.7 Empty states, errors, look

25. **Every hosting list and tab has an `EmptyState`** with a title, one sentence, a primary action, a docs link and, where
    one exists, the CLI equivalent. Inventory (tested): Projects, Resources, Canvas, Environments, Targets, Deployments,
    Builds, Logs ("Logs appear when the resource starts"), Metrics ("Metrics appear one minute after start"), Events,
    Alerts, Uptime, Domains, Variables, Volumes, Backups, Jobs, Previews, Notification channels, Recordings, Usage.
26. **Errors** use `ProblemState` with the problem `code`, a plain sentence and "Copy details" (request id); never a
    stack trace.
27. **Look** (constitution XI): Ever Works tokens, shadcn-solid (Kobalte), Tailwind 4, lucide-solid; light by default
    unless the system prefers dark, with the existing toggle (Q-H25-2). Vendor names only in provider
    plugins' own UI (R18); "Ever One", never a bare "Ever" (R132); no iframes (R10): previews open in a new tab.
28. **Shared components** in `packages/kit/ui`, each lazy-loaded where heavy: `TimeChart` (uPlot, MIT), `CodeEditor`
    (CodeMirror 6, MIT; YAML, JSON, Dockerfile, dotenv, Compose; unsaved-changes bar), `LogView` (virtualised, wrap,
    follow, find), `CopyAsCli`, `PlanPreview`, `ConfirmByName`, `StatusChip`, `ActivityCenter`. Tables: sort by header,
    click a value to filter, filter chips in the URL, row menus, density toggle, label filters (H01 resource `labels`,
    H23) where a list has labels. **Dependent create forms:** every create dialog asks the server for the options valid
    for what is already chosen (target capabilities from H03, sizes and regions from H27, classes and prices from H24's
    catalogue), so impossible combinations are never offered. Favourites: stars on projects and resources
    (`p_resources.stars`, per account), shown first in lists and in the palette.
28a. **Editors validate as you type:** `CodeEditor` checks App manifests and templates against their JSON
    Schemas (H01 manifest v2, H22 `ever-template.v2.schema.json`), Compose files through H05's Compose reader and
    `.env` text through H09's parser, and marks each problem at its JSON Pointer or line before Save; the server's
    validator stays the authority.

### 3.8 Mobile and performance

29. **Breakpoints:** < 640 px — a bottom bar (Overview, Projects, Activity, Alerts, More) and a top bar with the project
    switcher and search; 640–1,024 px — collapsible sidebar; ≥ 1,024 px — desktop. On phones: the canvas opens as its
    list; tabs scroll horizontally; tables become cards with row actions in a bottom sheet (`Sheet`); dialogs are
    full-screen sheets; the terminal gets a key bar (Esc, Tab, Ctrl, Alt, arrows, `|`, `~`, `/`) and a line-input
    mode (H18). Touch targets ≥ 44 × 44 px; no hover-only affordance.
30. **Installable app:** a web app manifest ("Ever One", icons, theme colours from tokens) and a service worker limited
    to the versioned app shell (network-first, never caching API responses) and Web Push (H17). No offline data: the
    "as of" rule still applies.
31. **Budgets** (constitution V, enforced by `size-limit` in CI for hosting chunks):
    each hosting page chunk ≤ 120 KiB gzip without its lazy editors and charts (CodeMirror ≤ 150 KiB, uPlot ≤ 50 KiB,
    xterm ≤ 120 KiB); the resource page renders in ≤ 1.5 s on the seeded corpus under a throttled mid-range profile.
31a. **Lighthouse gate:** CI runs Lighthouse (Apache-2.0) on the hosting pages of the page inventory against
    the seeded test server, light and dark, and fails below 100 for accessibility and best practices and below 90 for
    performance (the 100 % target is tracked on the dashboard); axe and the keyboard-only
    path stay per route (A-H25-1).
32. **Help:** each page header links its docs page (CI checks the link exists, constitution XII); "Or do it locally"
    hints (R3) where a CLI command exists; `?` popovers define target, environment, release and resource; feedback goes
    through the existing contact plugin. The assistant panel receives the current project and resource ids so "why is
    this failing?" works through the actions it may call.
33. **Copy** lives in per-plugin `copy.ts` modules so a later i18n spec can extract it; English only.
34. **Docs information architecture:** hosting docs live under `apps/docs` `platform/hosting/` in the
    console's order (projects and environments, resources by kind, targets, deploys, data, observability, access,
    billing); each spec ships its page as part of its definition of done, and every page header's docs link (decision
    32) points into this tree. Generated API/CLI references and `llms.txt` are H36's (decision 33 there).
35. **What's new:** an account-menu "What's new" panel shows the release notes CI writes into the release manifest (H35
    decision 9), on self-hosted and hosted installations alike; a dot marks unread notes per account.

## 4. Plugin and crate surface

| Crate / package | Tier | Change |
|---|---|---|
| `packages/runtime/plugin-host` | — | regions `resourceTabs`, `resourceActions`; `navFor` unchanged |
| `packages/shell/shell` | — | IA, bottom bar, activity centre slot, shortcut sheet, palette pages and id paste |
| `packages/kit/ui` | — | `StatusChip`, `ActivityCenter`, `TimeChart`, `CodeEditor`, `LogView`, `CopyAsCli`, `PlanPreview`, `ConfirmByName` |
| `packages/plugins/resources` | — | Overview, Resources, Canvas, resource page shell, onboarding, checklist, stars |
| `crates/plugins/resources` | T4 | `GET /v1/resources/graph`, `canvas_layouts`, `stars`, `GET /v1/resources/objects/{id}` |
| `crates/contracts/resources` | T1 | `KindRegistration.edges`, `ObjectResolvers` slot |
| `crates/plugins/search` | T4 | documents for resources, targets, servers |
| every frontend plugin of H03–H24 | — | registers its tabs and actions through the new regions (in its own spec) |
| `apps/app` | — | manifest, service worker, `size-limit` entries |

## 5. Acceptance criteria

- **A-H25-1** Every route in the page inventory renders inside the shell, passes axe and the keyboard-only path.
- **A-H25-2** The canvas graph equals `GET /v1/resources/graph` (property test over generated projects); saved positions
  survive reload and reach another member's browser; an edge drag creates an H09 reference (e2e).
- **A-H25-3** Tabs follow the registry: kinds without volumes show no Volumes tab; a hidden tab's API still refuses
  (control: the same request with the permission succeeds).
- **A-H25-4** Onboarding scenario 1 meets p50 ≤ 60 s and p95 ≤ 90 s over 20 runs, ≤ 3 screens, ≤ 4 inputs (recorded).
- **A-H25-5** Palette: jump, context action with confirmation, create walk, id paste (and 404 for a foreign id), recents,
  shortcuts — keyboard-only e2e; local list ≤ 50 ms, server results p95 ≤ 300 ms.
- **A-H25-6** A state change reaches canvas, list, resource page and activity centre within 2 s; with the stream down
  every hosting page shows "as of".
- **A-H25-7** No phase colour outside `StatusChip` (lint; a planted colour proves the lint fails).
- **A-H25-8** The empty-state inventory is complete (a test enumerates hosting routes with an empty fixture and finds an
  `EmptyState` with a primary action on each).
- **A-H25-9** At 360 × 740 and 390 × 844: no horizontal scroll, axe clean, every tap target ≥ 44 px (lint), the terminal
  key bar works.
- **A-H25-10** The app installs (manifest and service worker valid); the service worker never serves an API response
  from cache (with the network cut an API call fails; control: the app shell still loads from cache).
- **A-H25-11** `size-limit` budgets pass in CI for every hosting chunk; the resource page meets 1.5 s.
- **A-H25-12** "Copy as CLI" output, run against the test server, performs the same action (e2e for 10 actions).
- **A-H25-13** No vendor name appears outside provider plugins (copy lint over `copy.ts`; a planted name fails it);
  every docs link resolves.
- **A-H25-14** Create forms come from capabilities: on a fixture target without `volumes`, `gpu` or `l4` the options
  never appear (control: a target with them shows them).
- **A-H25-15** Deleting data asks for the typed name on console, CLI and MCP; `prevent_destroy` refuses a delete on
  every surface until cleared, and clearing is audited (control: a resource without the flag deletes).
- **A-H25-16** `CodeEditor` marks a planted schema error in a manifest, a template, a Compose file and a `.env` file at
  the right pointer or line; a valid file shows none.
- **A-H25-17** The Lighthouse gate of decision 31a runs in CI on every hosting page; a page with a planted
  accessibility fault fails it.
- **A-H25-18** Every console page header's docs link lands in the `platform/hosting/` tree; a hosting change without its
  docs page fails the docs check.

## 6. Not in this spec

Each tab's content (its own spec); the template gallery (H22); roles and audit pages (H23); usage page content (H24);
i18n and right-to-left layouts (later); native mobile apps (later); custom themes and UI scale (not planned:
constitution XI); white-label (H35); docs page content (each spec's own; decision 34 sets the tree); public status pages
(later).

## 7. Settled choices

| # | Topic | Choice |
|---|---|---|
| Q-H25-1 | Landing page of an `app` project | The canvas of `production`. |
| Q-H25-2 | Theme default (light or dark) | Light unless the system prefers dark (constitution XI), with a toggle. |
| Q-H25-3 | Canvas positions | Shared by the team, per project and environment. |
| Q-H25-4 | Environment of a first deploy | `production` of a new project. |
| Q-H25-5 | Installable app (PWA) | Offered, with the shell cache and push only. |
| Q-H25-6 | "Ever-managed capacity" in onboarding | Shown only when a platform target is offered to the workspace. |
| Q-H25-7 | Shortcut scheme | `g` + letter, `?`, `/`, Ctrl/Cmd+K. |
| Q-H25-8 | `prevent_destroy` by default | On for data-bearing resources in protected environments; off elsewhere (decision 13a). |
| Q-H25-9 | Lighthouse thresholds in CI | 100 accessibility and best practices, ≥ 90 performance; the 100 % target is tracked, not gated (decision 31a). |

## 8. Constitution check

I (regions in the plugin host; pages stay in their plugins; slots for edges and id resolution) ✓ · II (dagre, uPlot,
CodeMirror 6: MIT) ✓ · III (search indexes names only; layouts and stars are platform rows) ✓ · IV (A-H25-6) ✓ · V
(A-H25-11, size-limit in CI) ✓ · VI ✓ · VII (axe, keyboard, lints with planted failures) ✓ · VIII ✓ · IX (Copy as
CLI/API; every action through the action layer) ✓ · XI (Ever Works look, shadcn-solid, light default) ✓ · XII (docs
links checked) ✓ · XIII (D-H0; Zero project pages unchanged) ✓.
