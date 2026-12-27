# Plan H25: console UX for hosting

Spec: [spec.md](spec.md). Constitution check: spec §8.

## 1. Data model (`p_resources`, owned by `resources`, additive to H01)

```sql
CREATE TABLE p_resources.canvas_layouts (
  project_id TEXT NOT NULL, environment_id TEXT NOT NULL,
  positions JSONB NOT NULL,                 -- {"<node id>": {"x": 0, "y": 0}}, ≤ 500 entries
  viewport JSONB,                           -- last fit, informational
  updated_by TEXT NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (project_id, environment_id)
);
CREATE TABLE p_resources.stars (
  account_id TEXT NOT NULL, subject_id TEXT NOT NULL,   -- prj_… | res_…
  workspace_id TEXT NOT NULL, created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (account_id, subject_id)
);
CREATE TABLE p_resources.onboarding_dismissals (account_id TEXT NOT NULL, workspace_id TEXT NOT NULL,
  dismissed_at TIMESTAMPTZ NOT NULL DEFAULT now(), PRIMARY KEY (account_id, workspace_id));
```

Topic `resources` (H01) gains `canvas.layout_changed { project_id, environment_id, updated_by }` so other viewers
reload positions. The onboarding checklist is computed per request from facts (targets, resources, domains,
databases, members, notification channels) through slots and never stored.

## 2. Contracts

- `crates/contracts/resources`: `KindRegistration { …, edges: fn(&Spec) -> Vec<EdgeDecl> }` with `EdgeDecl { kind:
  references|routes|mounts|depends_on|runs|backs_up, to: ResourceRef | DomainRef | VolumeRef }` (default: none);
  `ObjectResolvers` slot: `register(prefix, resolver)` where `resolver(principal, id) -> Option<ObjectLink { kind,
  title, href }>` (each plugin answers for its own prefixes after its own access check).
- `packages/runtime/plugin-host`: `ResourceTab`, `ResourceAction` types; `FrontendPlugin.resourceTabs?`,
  `resourceActions?`; helpers `tabsFor(plugins, resource, can)`, `actionsFor(…)` (sorted, filtered by `kinds`,
  `permission`, `when`).

## 3. Backend endpoints (`resources` and `search`)

- `GET /v1/resources/graph?project=&environment=`: one keyset-free query over the environment's resources (bounded
  1,000) + `edges()` per kind + domain bindings via the `domains` read slot (H06) → `{ nodes, edges, layout }`.
- `GET|PUT /v1/resources/canvas-layouts/{project}/{environment}` (`resources:write` to save).
- `GET|PUT|DELETE /v1/resources/stars/{subject}` (signed-in person; subject must be readable).
- `GET /v1/resources/objects/{id}` (the `resources` plugin's router; `/v1/objects` is H34's object-storage plugin):
  dispatch by prefix to `ObjectResolvers`; 404 when unknown or unreadable.
- `GET /v1/resources/onboarding`: the derived checklist; `POST /v1/resources/onboarding/dismiss`.
- `search`: consumer subscribes to `resource.*`, `target.*`, `server.*`; documents `{ kind, id, title (names/slugs),
  path, permission }`; resync schedule includes them.

No new programs: onboarding and the activity centre observe H03's `deployments.rollout` and every program's
`program.transition` events (H02); canvas saves are plain transactional writes.

## 4. Frontend structure

| Package | Work |
|---|---|
| `packages/shell/shell` | nav groups and order per spec decision 1; bottom bar (< 640 px) and collapsible sidebar; `ActivityCenter` header slot; shortcut handler (`g` chords, `?`, `/`); palette pages (create walk), id paste, recents (local storage key `one-recents:<account>`), permission-aware context actions from `resourceActions` |
| `packages/kit/ui` | `StatusChip` (tone map, single source), `ActivityCenter`, `TimeChart` (uPlot wrapper, lazy), `CodeEditor` (CodeMirror 6 wrapper, lazy, languages loaded on demand), `LogView` (virtualised rows, wrap, follow, find), `CopyAsCli`, `PlanPreview`, `ConfirmByName`, card-table responsive pattern, `KeyBar` for terminals |
| `packages/plugins/resources` | Overview (workspace), Resources list, Environments, Canvas (SVG renderer, dagre layout in a worker, minimap, keyboard model, list twin), resource page shell (header from H01 + `tabsFor` + `actionsFor`), Overview tab, Settings tab frame (sections contributed by owners through `resourceTabs` sub-slots or links), onboarding flow and checklist, stars |
| `apps/app` | `manifest.webmanifest`, `sw.ts` (shell precache with a build hash, network-first navigation, no API caching, push + notificationclick from H17), `size-limit` config for hosting chunks |

Canvas implementation notes: layout runs in a Web Worker (dagre) to keep the main thread free; positions merge as
saved positions first, auto layout for the rest; selection and focus are one model shared by mouse, keyboard and the
list twin; zoom uses CSS transforms on a single `<g>`; edges are recomputed only for moved nodes.

## 5. Tests

- Shell/kit: vitest + Solid testing library for regions, `tabsFor`/`actionsFor`, `StatusChip` tone map, palette
  pages, shortcuts; lint rules (`no-phase-colour`, `no-vendor-copy`, `min-touch-target` via computed styles in the
  viewport tests).
- e2e (server e2e harness + browser): onboarding timing on `node-sandbox` (20 runs, recorded), canvas graph property
  test, edge-drag reference, live propagation within 2 s, stream-down "as of", copy-as-CLI round trips, id paste.
- Accessibility: axe and keyboard-only tests extended to every new route (existing `pages.a11y.test.tsx`,
  `pages.keyboard.test.tsx`), including the canvas list twin.
- Viewports: 360 × 740 and 390 × 844 snapshots, horizontal-scroll check, key bar.
- Performance: `size-limit` in CI; resource page render budget measured against the seeded corpus with a throttled
  profile.

## 6. Phases

1. Plugin-host regions, `StatusChip`, resource page shell, Overview tab, Copy as CLI (A-H25-3, 7, 12).
2. Canvas: graph endpoint, edges from kinds, renderer, layout persistence, list twin, compare (A-H25-2).
3. Palette for hosting, search documents, `ObjectResolvers`, shortcuts (A-H25-5).
4. Onboarding flow and checklist; activity centre and toasts; live propagation (A-H25-4, 6).
5. Empty-state inventory, errors, help links (A-H25-8, 13).
6. Mobile layout, PWA, budgets in CI (A-H25-9, 10, 11); docs (`docs/platform/console.md`, keyboard shortcuts page)
   (A-H25-1).
