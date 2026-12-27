# Spec 007: Hardening

**Parent:** [spec 001](../001-platform/spec.md), [rules.md](../001-platform/rules.md).

This spec sets the performance budgets and how they are measured, the accessibility checks, trace export, and the security
review: [security.md](security.md) (controls and the threats the team isolation answers) and
[threat-model.md](threat-model.md). §2 also holds four decisions about the registry read-back, the console's permission
tokens, plan limits during a provider outage, and AI cost.

## 1. Scope

| Piece | What it delivers |
|---|---|
| Load test | `ever-one loadtest`: seeds a corpus, drives the hot API paths and the real-time hub, and checks the p99 budgets below. It reports in JSON and runs in CI at a small scale. |
| Observability | An optional OTLP trace exporter (NFR-008), behind the `otlp` cargo feature, configured by the standard `OTEL_EXPORTER_OTLP_*` variables. |
| Accessibility | The axe check (NFR-009) for the shell and every page with a stubbed API, and a check that each page is keyboard-only operable. Both run under jsdom on the source, over the same pages and fixtures (not on the built app; decision 4). The keyboard-only check judges the DOM and focus: no mouse-only control, no positive `tabindex`, every shown, enabled control in the tab order (one stop per roving-tabindex composite), focus moving to each stop, and dialogs, sheets and menus that open on Enter, take focus, close on Escape and hand focus back. jsdom lays nothing out, so whether focus is visible and whether the tab order follows the reading order on screen are not checked; they need a browser. |
| Security walkthrough | [`security.md`](security.md): every NFR-005 control and every OWASP ASVS L2 chapter that applies, mapped to the code and the test that proves it. |
| Docs | Every plugin has a page on `one-docs.ever.co` (the docs app, `apps/docs`). |

## 2. Decisions

1. **Budgets (NFR-004).** Measured on one `ever-one` instance (2 vCPU) against Postgres, with a corpus of 1,000 teams, 10,000 projects and 100,000 deployments:
   - reads (`/v1/auth/me`, `/v1/projects`, `/v1/search`, `/v1/billing`): p99 ≤ 50 ms at 200 req/s;
   - writes (project create, deploy enqueue): p99 ≤ 150 ms at 20 req/s;
   - real-time: 5,000 concurrent SSE subscribers, with an event fan-out p99 ≤ 250 ms;
   - presence: 1,000 sockets across 100 rooms, with the snapshot latency p99 ≤ 100 ms.

   CI runs the same harness at 1/20 of the scale, with the same p99 budgets, so that regressions show up per PR.
2. **The load tool lives in the binary.** It is `ever-one loadtest`, not a separate load tool, so the scenarios use the same typed clients and seeders as the e2e tests, and nothing new is installed. Seeding goes through the public API and the seed helpers, never through raw SQL into another plugin's tables.
3. **OTLP stays optional.** The default build has no OpenTelemetry dependency. With `--features otlp` and `OTEL_EXPORTER_OTLP_ENDPOINT` set, spans are exported over OTLP/HTTP. Logs stay `tracing` JSON on stdout.
4. **The axe check runs on a stubbed API**, so it needs no Postgres and runs in the web CI job. Pages that need data get fixtures.
   - **The kit:** `packages/kit/ui/src/a11y.test.tsx` runs axe-core (WCAG rules, under jsdom) over every kit component composed as pages compose them: header, form fields, tabs, table, alerts, an open dialog, and the sign-in layout. The composed page and the sign-in layout are judged as whole documents (one `main`, an `h1`, `region`), and a rule that errors under jsdom fails the test rather than passing as incomplete. jsdom computes no colours, so `contrast.test.mjs` checks every text-on-surface token pair against 4.5:1 in light and dark, compositing translucent dark surfaces.
   - **What the kit keeps to:**
     - `CardTitle` is an `h2`, with `level={3}` for a card nested inside another section, so no heading level is skipped under the page's `h1`.
     - The destructive red is `#dc2626` in light mode, which reaches 4.5:1 both under white text and as text on white. Dark mode uses `#ef4444` with dark button text.
   - **Page level:** `apps/app/src/pages.a11y.test.tsx` renders every routed page the way the app does, on a stubbed API with fixtures. A shell route renders inside the shell with every enabled plugin (navigation, header actions, the assistant, the consent banner); a public route (sign-in, a sign-in link, an invitation) renders alone. Adding a page means adding its fixtures and one line.
     - **What a test waits for:** the page's own data, inside `main` (not a spinner or an error), and, in the shell, the consent banner and the assistant's conversations. A request no fixture answers fails the test, so no part of a page is judged in an error state. The stub answers by path and query first, then by path; `fetch` and `EventSource` are stubbed before the session loads.
     - **What axe judges:** the whole document, so the page-level rules run on every page: one `main`, an `h1`, a way to skip to the content, and all content inside landmarks (`region`). Two rules are off because jsdom lacks what they need: `color-contrast` (no computed colours; the token contrast test covers it) and `label-content-name-mismatch` (it draws text on a canvas). A rule that errors for any other reason fails the test instead of passing in silence.
     - **Covered: every route that renders a page.** A test walks every plugin's routes (the plugins `one.plugins.json` builds with) and the app's own, and fails on one that has no page test and is not a known redirect. The redirects (`/dashboard`, `/projects`, `/sign-up`, `/account`, `/billing`, `/org/compute`, `/team/secrets`, `/webhooks`) render nothing of their own.
       - Projects: the landing, a new project (create and import), a project (overview, activity and settings), and Git & registry settings.
       - Sign-in and a sign-in link (signed out), contact, and an MCP client's consent.
       - Team settings (all six tabs), a new team, an invitation (signed in and signed out), billing, webhooks, and the team's secrets, compute, deployments, domains, builds and logs.
       - A project's integrations, secrets, compute, deployments, a deployment, domains, builds, logs and surfaces (a view with every node kind).
       - The console index and a project's console (ended sessions only, so no socket opens).
       - Notifications, search, a CLI device login, and account settings (all five tabs).
       - The staff tools: all seven tabs, the enrol and confirm-it's-you gates, and a non-staff visitor.
       - Hello, the app's fallback landing, and the 404.
     - **What pages keep to:**
       - A table's action column has a visually hidden "Actions" header, and a view table's unlabelled column names itself to screen readers with its key.
       - `AuthLayout` (sign-in, sign-in links, invitations) renders its form column as `main`, with the theme toggle inside it.
       - `EmptyState` takes `level={1}` when it is the whole page (the 404 page, the staff tools' not-found answer).
   - **Keyboard-only:** `apps/app/src/pages.keyboard.test.tsx` runs over the same pages and fixtures as the axe check. Both take the page list (`PAGES`) and the renderer from `apps/app/src/test/pages.tsx`, and the stubbed API from `apps/app/src/test/api-stub.ts`. The checks are in `apps/app/src/test/keyboard.ts`, and `keyboard.test.tsx` beside it tests each rule on small pieces of markup.
     - **What it checks on every page:**
       - Every shown element that handles clicks is one the keyboard can use too. A click here is a `click`, `dblclick`, `mousedown` or `pointerdown` handler: a Solid delegated one (`$$click`), an `on…` property or an `on…` attribute. The element must be one of three things:
         - a native control the keyboard reaches and activates (a button, a link with an `href`, a form control, a `summary`, a label for a control);
         - a custom one with a fitting `role`, `tabindex="0"` (or `-1` inside a roving-tabindex composite) and a key handler;
         - a roving-tabindex composite with a key handler of its own. It is used through its members, and its pointer handlers serve them: Kobalte's tab lists keep a press on the list's own scroll area from taking focus away.

         Only what is not rendered is left out: under `hidden` or `inert`, an inline `display: none` or `visibility: hidden`, or a closed `details`. `aria-hidden` is not enough, since it hides an element from assistive technology but not from the mouse.
       - No `tabindex` is above 0.
       - Every shown, enabled native control is in the tab order. The exception is a roving-tabindex composite (`tablist`, `menu`, `menubar`, `radiogroup`, `listbox`, `grid`, `treegrid`, `tree`, `toolbar`), which must have exactly one stop.
       - Focusing each stop makes it the active element.
     - **Popups:** thirteen triggers are pressed with Enter, as a browser does it: a `keydown`, then the click it gives a native button unless a handler prevented it.
       - The kit's Dialog: add a webhook endpoint, delete a team, delete a project, deploy, add a server, a new API key, and delete an account.
       - The kit's Sheet: a webhook endpoint, and a build.
       - The kit's DropdownMenu: the account menu and the team switcher.
       - A kit Dialog opened from a DropdownMenu item: a server's "More actions" menu on the team's compute page, ArrowDown to "Remove", and Enter on it.
       - The shell's command palette.

       Each one must open, move focus inside, close on Escape, and hand focus back to its trigger. For the dialog opened from a menu item, that trigger is the menu's. While a dialog or sheet is open, its content is judged by the same four rules.
     - **What jsdom cannot check:**
       - Whether focus is visible: a focus ring needs computed styles.
       - Whether the tab order follows the reading order on screen: that needs layout.

       Both are left to a review in a browser. Tab itself is not simulated, because jsdom has no sequential focus navigation. A modal's focus trap is checked only through its sentinels (see the allowances). The command palette has no trap: Tab can leave it for the page behind its backdrop.
     - **What the kit and the pages keep to:**
       - **Dialog and Sheet.** The kit's dialogs are opened by state, without a Kobalte `Dialog.Trigger`, so both remember what had focus as they open, and return focus there when they close (`packages/kit/ui/src/return-focus.ts`). A dialog opened from a menu item remembers the menu's trigger instead, since the item goes with the menu. The trigger is what the menu is labelled by, through any submenus to the outermost menu. When what opened a dialog is gone by the time it closes, focus is left where Kobalte puts it. When Kobalte finds focus already moved outside the dialog, it stays there.
       - **Command palette.** It returns focus to what opened it, and Escape closes it from anywhere inside.
       - **Switch.** The kit's `Switch` is a native checkbox with `role="switch"` inside its label, so no handler sits off the input. Its state is the checkbox's own `checked`, with no `aria-checked` beside it. The track shows a focus ring.
       - **Tables whose rows open an item.** The row's first cell holds a link or a button that opens the same item.
     - **Allowances (two),** each with its reason in `ALLOWANCES` in `keyboard.ts`:
       - **A clickable table row.** A row that opens its item on click (the kit's `Tr` with `onClick`) is not flagged when its first cell holds the row's opener: a button or link in the tab order, marked `data-row-opener`, that opens the same item. The row is a larger mouse target for that control. A row without one is flagged, and so is a row whose first cell holds some other control. The openers are in the staff tools' directory, the builds, webhooks and deployments tables.
       - **Focus-trap sentinels.** Kobalte puts a visually hidden, tabbable `span[data-focus-trap]` at each end of a modal dialog. Focusing one hands focus on to the far end of the dialog, which is how Tab wraps inside it. A sentinel passes only when focus lands on another element inside the same dialog.
5. **The bar.** The load-test budgets hold, every enabled page is clean under the axe check and the keyboard-only check, and
   `security.md` §6 lists every residual risk with the reason it is accepted.

6. **Registry read-back (R1, R9): Git is canonical, Postgres mirrors addresses.**
   - **Triggers.** A team's registry repo is watched like a data repo: its pushes and the 15-minute reconciler read the `projects/` directory at HEAD whenever HEAD differs from `last_synced_sha`.
   - **Credential.** Reads use the watch credential: the GitHub App installation, or the team member's token for GitLab. Two contract methods do the reading, `watch_list(workspace, repo, dir, ref)` and `watch_file(…)`. A host that cannot read returns `None`, and that skips the read-back without failing anything.
   - **Applying.** Each `projects/<name>.yml` that Zero's strict reader accepts is applied:
     - A new name becomes a project, with `seeded_from = registry` and its own watch.
     - A changed `dataRepo` re-points the existing project. Git wins.
     - A committed project whose file is gone is archived (R44): its watch stops and its repo is untouched.
     - A file that fails validation is skipped and audited as `registry.entry_invalid`, never half-applied.
   - **Loops.** The platform's own writes are read-merge (R8), so reading them back changes nothing.
   - **Proof.** An e2e test seeds a fake registry with a `0 ui`-written entry, pushes, and sees the project appear. It then edits the entry's `dataRepo` and sees the project re-pointed, then deletes the file and sees the project archived.
7. **Console permission tokens (R25).** There are three:

   | Token | What it allows | Who has it by default |
   |---|---|---|
   | `console:read` | watch a session's output; attach read-only | viewer and above |
   | `console:write` | type in a session, and end any session in the team | member and above |
   | `console:create` | open a session | member and above |

   A custom role that should watch but not type gets `console:read` alone; the socket attaches read-only. Ending a session is `console:write` because a member who can type can already stop the program. `cache:invalidate` belongs to personalization (spec 005 §3).

8. **Plan limits and provider outages (R32, R36).**
   - A plan may set `limits` (`servers`, `sessions`). Compute and the console apply the lower of the plan's limit and the operator's own cap (`compute.max_servers`, `console.max_sessions`). The default catalogue sets no limits beyond included usage. An operator adds them in the billing plugin's plan config.
   - During a payment-provider outage, a team keeps its last-synced plan and standing (the mirror). It is not dropped to Hobby. Billing converges by re-reading the provider once it answers. An outage never takes paid features away, and nothing is charged while it lasts.

9. **AI cost and bring-your-own-key (R110, R124).**
   - **Console sessions.** A session's `0` exports its agent spans as OTLP/JSON to `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`. The console sets that to the session's own endpoint, `/v1/console/otlp/<token>/v1/traces`.
     - The token is write-only and stored hashed. It sits in the path, so it works whether or not the framework sends auth headers from the environment (`OTEL_EXPORTER_OTLP_(TRACES_)HEADERS`).
     - Every `agent.generate` span's `cost.usd` is counted once and billed as AI at cost (`console.ai_usage` → `ai_cost_micro_usd`). A call is keyed by trace, span and timing, because the framework derives span ids from its trace, so two calls can share one.
     - Only the operator's `pass_env` can replace the endpoint; a project's declared secrets cannot.
   - **Self-reported, and so bounded.** The cost is the program's own report. A project that does not export spans is not metered, and each span is capped at $10 and each export at $100.
     - Metering at the source would need a platform model gateway that the framework can be pointed at, and Zero's local provider is loopback-only. So an operator who passes a platform model key through `pass_env` bears what goes unreported.
   - **BYOK.**
     - **Assistant.** A team brings its own key by setting the team-wide secret `OPENROUTER_API_KEY` in `production`. The assistant, which runs server-side, calls the gateway with it.
     - **Console.** A session uses the team's key only when the project's `ever.yml` declares it (`env: OPENROUTER_API_KEY: "secret:…"`). A production key is never injected unasked into every member's console.
     - In both cases nothing is metered: the team pays its provider directly. The assistant still records the cost on the message.
10. **The dangling re-check cadence (R42): every six hours.**
    - The `projects.pointers` job runs every 15 minutes. Each run checks the projects that are due, at most 50 and for at most two minutes: each active project every six hours, the longest-unchecked first, and one with a recent miss after 30 minutes. Six hours is the same cadence as the watch access re-check ([security.md](security.md) T9).
    - **There:** the host's watch (the GitHub installation) can read the repository, or a member with `projects:read` can see it with their own account.
    - **Gone:** members answered "not found" twice in a row. A refused token (revoked, SAML, the app taken away) says something about the token, not the repository, so it concludes nothing. So do a failed answer, stopping at the 20-member cap, and a team with no connected member.
    - **When it changes:** the project goes `dangling` and its watches stop; it comes back with them when the repository is there again. Both changes are compare-and-set on the status and the address that were checked, and both are audited (`project.dangling`, `project.restored`). Nothing is ever deleted.
    - **What it leaves alone:** only a project this check marked dangling is brought back by it. One dangling because its registry entry was removed stays dangling. The registry's read-back does not bring back a project whose repository is gone, unless its entry now points somewhere else.
    - **Manual check:** the "check" button still checks at once, as the person.

## 3. Acceptance

- `ever-one loadtest --scale 1` passes the budgets on the reference machine, and `--scale 0.05` passes in CI.
- The axe check is clean for every page.
