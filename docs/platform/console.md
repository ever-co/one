---
title: "The console"
description: "How the Ever One console shows state and asks before it removes something: status words, copy buttons, typed-name confirmation, empty lists."
sidebar_position: 13
---

The console is the web app you sign in to. Every action in it is the same action the REST API, the `ever-one` CLI and MCP reach, so anything you do here you can also script. This page describes the conventions its pages share.

## Finding your way

**The header says where you are**, scope by scope: the team, then the **project** picker, then the **environment** picker, then the page and what is open on it (`team / shop / production / Resources / web`). The pickers are also how you move:

- The project picker lists the team's projects (the most recently changed first) with **All projects** and **New project**. Picking another project keeps you on the same page when every project has it (Logs stays Logs); otherwise it opens that project's home.
- The environment picker filters the pages that are per environment (it sets `?env=` in the address, so the view can be shared). On a resource's page it shows the resource's environment, and picking another one opens the resource of the same name there. On a page that shows every environment it reads "All environments"; picking one opens the project's resources in it.

**The sidebar always holds every group**: inside a project, the project's navigation comes first and the team's navigation and team settings fold under their headings (one click opens them); on a team-wide page there is no project block. Nothing is swapped out. Each group has sections:

| Group | Top | Sections |
|---|---|---|
| Project | Overview, Resources, Environments | Deliver (Deployments, Builds) · Network (Domains) · Observe (Logs) · Configure (Secrets, Compute) · Ever Zero (Dashboard, Console, Integrations; only on Ever Zero projects) |
| Team | Projects | Infrastructure (Targets, Servers, Cloud providers) · Network & domains · Observe · Activity (Operations, Deployments, Builds, Jobs) · Marketplace (Apps) · Ever Zero (Console) |
| Team settings | Billing, Compute, Webhooks, Git & registry, Secrets, Single sign-on, Team settings | |

Old addresses keep working. Search (Ctrl/Cmd+K) is the button at the right of the header.

**Search** finds pages and commands by name, and inside a project its resources and environments: type `web`, or `production/web` for one environment (`prod/w` works too). Paste a resource id (`res_…`) or an operation id (`prg_…`) to open it from anywhere. With nothing typed it lists the pages you last opened from it (for this visit). Every result opens in place, without reloading the page.

**On a phone** the sidebar is a menu (the button at the top left, or **All pages** at the bottom), and a bar at the bottom of the screen holds the main pages of where you are: Overview, Projects and Operations for the team; the project's Overview, Resources and Deployments inside a project; then **Search**. Dialogs fill the screen and keep their buttons at the bottom while their content scrolls, tabs stay on one line and scroll sideways, tables become cards, and every button and tab is at least 44 pixels high on a touch screen.

For plugin authors, the navigation is data. A nav item names its group and, optionally, a `section`: one of the built-in ids (`workloads`, `infrastructure`, `data`, `ai`, `network`, `observe`, `activity`, `marketplace`, `platform`, `zero`, `development` for the team group; `deliver`, `network`, `observe`, `configure`, `zero` for the project group) or one the plugin declares itself with `navSections: [{ id, label, group, order }]`. A section with no visible item is not drawn; an item in a section nobody declared sits at the top of its group. `when(scope)` receives the project in the URL and its kind (`onZeroProject` is the ready-made condition), `match` lists more path prefixes under which the item is the current one, and `environments: true` says the page filters by the header's environment, and `pin` (a number; lower first) puts the item in the phone's bottom bar, which holds the first three pinned items of the scope. A palette command gives an `href` (opened in place) rather than a `run` that reloads; `commandSearch.search(query, signal, scope)` receives the project the palette was opened in. A scope picker is `scopeSwitchers: [{ id, order, component }]`; a page adds crumbs after its nav item with `useBreadcrumb(() => [{ label }])`.

## The team's Overview

**Overview**, the first entry of the sidebar, is the team at a glance:

- **Get started**: a checklist worked out from what exists each time you open the page (nothing is stored): create a project, add a resource, attach a server, add a domain, invite a teammate. A step you may not take is not listed. **Hide** puts it away for the visit.
- A card from each part of the platform this installation runs: **Projects** (how many of each kind, the latest), **Resources** (how many there are, run, wait for a target, and any that failed), **Operations** (running, waiting, failed lately, the last finished), **Infrastructure** (servers, how many are online, targets and their health), **This period** (spend, the cap, the plan, and whether metered work is paused).

The resources count reads the first 25 projects and says so when there are more.

For plugin authors: `overviewCards: [{ id, order, wide?, permission?, component }]` adds a card, `checklist: [{ id, label, description?, href, order, permission?, done }]` adds a step (`done` asks the API and returns whether the step is done), and `projectCards: [{ id, order, component }]` (or a bare component) adds a card to an app project's overview, which receives `{ projectId }`.

## Status words

A state is always shown as a **chip: an icon and a word**, tinted by one of six tones. The colour is never the only signal.

| Tone | Means | Examples |
|---|---|---|
| neutral | at rest, or nothing to report | Stopped, Canceled, Waiting for a target |
| info | accepted, not started yet | Pending, Queued, Starting, Waiting |
| progress | working now | Deploying, Building, Running (a build or an operation), Converging |
| success | a good end, or healthy | Running (a resource), Ready, Done, Succeeded |
| warning | needs attention, still working | Degraded, Deleting, Overdue |
| danger | failed | Failed |

The same idea reads the same everywhere: work in flight is always "progress", a failure is always "Failed" in red with a cross, whether it is a resource, a deployment, a build or a long-running operation.

| What | States |
|---|---|
| Resource (its phase) | Waiting for a target, Pending, Deploying, Running, Degraded, Failed, Stopped, Asleep (scaled to zero, wakes on its next request), Paused (held by a person), Deleting, Deleted |
| Deployment | Queued, Building, Ready, Failed, Canceled, Unknown |
| Build | Starting, Running, Done, Failed |
| Operation | Running, Waiting, Succeeded, Failed, Canceled |
| A step of an operation | Running, Done, Failed, Canceled |

**Waiting for a target** means the resource is defined and has nowhere to run yet: nothing is wrong with it. A state the console does not know yet is shown as the server names it, in the neutral tone.

While a resource's target has not caught up with its newest change, a second chip says **Converging** with the generations (`1/2`).

## Copy buttons

Ids (`res_…`, `env_…`), digests, URLs and commands have a copy button. It confirms with a tick, announces "Copied" to a screen reader, and says so when the browser refuses access to the clipboard.

Specs, releases, plans and payloads are shown in a read-only viewer: JSON folds node by node (with the keyboard too), **Expand all** and **Collapse all** act on the whole document, and **Copy** copies all of it whatever is folded.

## Deleting asks for the name

An action that removes something opens a dialog that says what will happen and what can be undone, and asks you to **type the name** of the thing. The button stays disabled until the name matches exactly. The dialog also shows the same action as a `ever-one` command.

Today this covers deleting a resource and deleting a custom environment. A deleted resource can be restored for 7 days from the **Deleted** view of the project's Resources page; see [Resources](/platform/resources#delete-restore-purge).

## Empty lists

A list with nothing in it says what belongs there and offers the first step: a button, the same step as a command you can copy, and a link to the documentation page. A list that is empty only because of a filter says so and offers to clear the filter.

## Lists and tables

The lists of operations, deployments, builds, servers and an environment comparison work the same way:

- **Sort** by a column with its header (click again for the other direction, a third time for the list's own order). Dates start with the newest. The sort is part of the address (`?sort=started:desc`), so a sorted list can be shared. A list loaded in pages (deployments) says when the sort covers only the loaded rows.
- **Filters** show as chips above the list (`Status: Running`); each chip removes its filter, and **Clear all** removes them all. Filters are in the address too.
- **⋯** at the end of a row opens its actions (open it, copy its id, show only the operations on the same resource, cancel, use a server as the team runner, rotate its token, remove it). A click anywhere else on a row opens it where the row has a page.
- **Compact rows** fits more rows on the screen, for every list, until you leave.
- On a phone each row is a card with the same values, and the sort is a **Sort by** menu.

## Resource pages and their tabs

Every resource has a page of its own (see [Resources](/platform/resources#a-resources-page)). Its tabs and the buttons in its header are a **region** that plugins fill: the resource model contributes Overview, Spec, Releases, Operations and Settings for every kind, and a feature adds its own tab for the kinds it serves. A tab is shown when the resource's kind is one it names and you hold its permission; the API checks the tab's requests regardless.

For plugin authors: declare `resourceTabs: [{ id, label, kinds, order, component, permission?, when? }]` and `resourceActions: [{ id, label, kinds, order?, run | href, permission?, destructive? }]` in `definePlugin`. `kinds` is a list of kind ids or `"*"`; `id` is the URL segment; `component` receives `{ resource, project, refetch }` and should be `lazy`. Suggested order: Overview 10, Deployments 20, Builds 25, Logs 30, Metrics 40, Events 45, Activity 48, Networking 50, Variables 60, Volumes 70, Backups 75, Jobs 80, Terminal 90, Files 95, Settings 100.

## Accessibility

Every page is checked with axe and walked with the keyboard alone in the test suite.

**Apps** (Marketplace) lists the apps this installation runs or announces, from `GET /v1/apps`: each card has the app's status (Live, Beta, Coming soon), what it does, how it is deployed, its source repository and license, and **Open** once it is served. The categories filter the list (`?category=`).

A plugin adds a section to a server's page with `serverSections: [{ id, order?, permission?, component }]`; the component gets `{ server }` (its id, runner id, name and status). Sections come after the page's own, in `order` (default 100).

A hosting page's header links to its page of this documentation (**Docs**). Two more checks run in CI for plugin authors: every built chunk has a size budget in gzipped KiB (`apps/app/size-budget.json`; a page is its own chunk, budget 16; run `pnpm --filter @ever-one/app size` after a build), and a state is shown with `StatusChip`, never a `Badge` whose tone the page computes (`node tools/check-status-colours.mjs`; files that still have such badges are listed in `tools/status-colours-baseline.json` and may only lose them). Dialogs return focus to the control that opened them; scrolling regions can be focused and scrolled from the keyboard; motion (a spinning "working" icon) stops when the system asks for reduced motion.
