/**
 * The frontend half of the plugin contract. A plugin package default-exports
 * `definePlugin({...})`; the app's composition root imports only the enabled ones (a Vite
 * virtual module generated from `one.plugins.json`), so a disabled plugin ships zero bytes.
 *
 * Plugins never import each other. They contribute to named shell **regions**: navigation groups
 * and their sections, the header's scope switchers and breadcrumb, header actions, account-menu
 * entries, project cards, command-palette items, the tabs and actions of a resource's page, and
 * the head of a Found page and what it offers on each found thing.
 */
import { type Component, createSignal, type JSX } from "solid-js";

/** Where a nav item goes. `workspace` = the team-wide product nav, `project` = re-scoped to the
 *  selected project, `team` = the Team group (billing, registry, webhooks…). */
export type NavGroup = "workspace" | "project" | "team" | "account";

/** What the navigation is scoped to right now: the project in the URL, and what is known of it. */
export interface NavScope {
  /** The project's slug, from the URL; `null` on team-wide pages. */
  projectId: string | null;
  /** The project's kind (`zero`, `app`) once a plugin has read it; `undefined` until then. */
  projectKind?: string;
}

export interface NavItem {
  label: string;
  /** For `project` items, `:projectId` is filled from the selected project. */
  href: string;
  icon?: Component<{ class?: string }>;
  group: NavGroup;
  /**
   * The section of the group it sits in: the id of a `NAV_SECTIONS` entry or of a section a plugin
   * declares in `navSections`. Without one (or with an id nobody declared) it sits at the top of
   * its group.
   */
  section?: string;
  /** Lower sorts first, within its section. Default 100. */
  order?: number;
  /** A permission the user must hold for the item to show (the API enforces it regardless). */
  permission?: string;
  /**
   * Shows the item only while this returns true (read reactively: a signal the plugin sets once
   * it knows, e.g. that the account is staff; or the scope, e.g. only on Ever Zero projects).
   * Absent: always shown. UI only; the API decides.
   */
  when?: (scope: NavScope) => boolean;
  /**
   * More paths under which this item is the current one, as prefixes with `:projectId` filled
   * (`/projects/:projectId/env/` for the Resources item: a resource's page lives there).
   */
  match?: string[];
  /** The page filters by the header's environment (`?env=`): the environment switcher applies. */
  environments?: boolean;
  /**
   * Pinned to the bottom bar a phone shows (no sidebar there), in this order: the bar holds the
   * first `PINNED_MAX` showing items of the scope you are in (the project's inside a project, the
   * team's otherwise). Unpinned items are one tap away in the menu.
   */
  pin?: number;
  /**
   * A count shown beside the label, read reactively (approval requests waiting, say); `0` or
   * `undefined` shows none. It is part of the link's name, so a screen reader hears it too.
   */
  badge?: () => number | undefined;
}

/** For a nav item's `when`: only on Ever Zero projects (shown until the project's kind is known). */
export const onZeroProject = (scope: NavScope): boolean => scope.projectKind !== "app";

/** A titled part of a navigation group. Items name it by `id`; a group shows its sections in order. */
export interface NavSectionDef {
  /** `[a-z][a-z0-9-]*`, unique within its group. */
  id: string;
  label: string;
  group: NavGroup;
  /** Lower sorts first. Default 500. */
  order?: number;
}

/**
 * The sections every installation knows, so a plugin places its item without declaring one (the
 * areas of the hosting program). A section is drawn only when a composed plugin puts a visible item
 * in it, so an installation without functions has no Workloads heading. A plugin for an area not
 * listed here declares its own in `navSections`.
 *
 * Team group, in order: Workloads (functions, sandboxes), Infrastructure (targets, servers, pools,
 * clusters, providers, machines, regions, connectivity), Data (databases, backups), AI (inference,
 * inference nodes, agent machines), Network & domains (domains, traffic, firewall, certificates),
 * Observe, Activity (operations, deployments, builds, audit), Marketplace (listings, support,
 * compliance), Platform (namespaces for vendors), Ever Zero, Development.
 * Project group: Deliver, Network (domains, traffic, firewall), Observe, Configure, Ever Zero.
 */
export const NAV_SECTIONS: NavSectionDef[] = [
  { id: "workloads", label: "Workloads", group: "workspace", order: 150 },
  { id: "infrastructure", label: "Infrastructure", group: "workspace", order: 200 },
  { id: "data", label: "Data", group: "workspace", order: 300 },
  { id: "ai", label: "AI", group: "workspace", order: 400 },
  { id: "network", label: "Network & domains", group: "workspace", order: 500 },
  { id: "observe", label: "Observe", group: "workspace", order: 600 },
  { id: "activity", label: "Activity", group: "workspace", order: 700 },
  { id: "marketplace", label: "Marketplace", group: "workspace", order: 750 },
  { id: "platform", label: "Platform", group: "workspace", order: 780 },
  { id: "zero", label: "Ever Zero", group: "workspace", order: 800 },
  { id: "development", label: "Development", group: "workspace", order: 950 },
  { id: "deliver", label: "Deliver", group: "project", order: 200 },
  { id: "network", label: "Network", group: "project", order: 250 },
  { id: "observe", label: "Observe", group: "project", order: 300 },
  { id: "configure", label: "Configure", group: "project", order: 400 },
  { id: "zero", label: "Ever Zero", group: "project", order: 500 },
];

/**
 * A control in the header's breadcrumb that picks a scope (the project, the environment). The
 * plugin that owns the scope's data provides it; the shell draws them in order after the team.
 */
export interface ScopeSwitcher {
  id: string;
  /** Lower sits further left. The project is 10, the environment 20. */
  order?: number;
  /** Shown only inside a project (the environment picker): on team-wide pages it is left out. */
  needsProject?: boolean;
  component: Component<ScopeSwitcherProps>;
}

export interface ScopeSwitcherProps {
  /** The project in the URL, or `null` on team-wide pages. */
  projectId: string | null;
  /** Whether the current page filters by the environment (its nav item says `environments`). */
  environmentApplies: boolean;
}

/** One step of the header's breadcrumb after the scopes: a page, then what is open on it. */
export interface Crumb {
  label: string;
  /** An in-app path; the last crumb (where you are) has none. */
  href?: string;
}

export interface RouteDef {
  path: string;
  /**
   * The page. Declare it with Solid's `lazy(() => import("./pages/…"))` so it ships as its own
   * chunk and only the plugin's definition sits in the main bundle; the app shows a loading state
   * while the chunk arrives. Use an eager component only for a first paint (the sign-in page).
   */
  component: Component;
  /** Routes outside the signed-in shell (sign-in pages, invitations). */
  public?: boolean;
}

export interface CommandItem {
  label: string;
  hint?: string;
  /** Runs the command. A command has this, an `href`, or both (`href` wins in the palette). */
  run?: () => void;
  /** An in-app path the palette opens without reloading the page. */
  href?: string;
}

/**
 * Server-backed results for the command palette (the `search` plugin). The palette calls `search`
 * with the trimmed query once the person pauses typing (and only from a couple of characters on),
 * aborts calls a newer query supersedes, and shows a few results under its own group. A rejection
 * shows nothing, so the palette keeps working offline or when the server lacks the feature.
 */
export interface CommandSearch {
  /** The palette group the results go under ("Search"). */
  group: string;
  /** `scope` is where the palette was opened: the project in the URL, if any. */
  search: (query: string, signal: AbortSignal, scope?: NavScope) => Promise<CommandItem[]>;
  /** One entry under the results, for all of them (the full results page). */
  more?: (query: string) => CommandItem;
}

/**
 * A resource as its page hands it to tabs and actions: the fields every kind has, out of what
 * `GET /v1/resources/{id}` answers. The resources plugin owns the full shape.
 */
export interface ResourceRef {
  id: string;
  project_id: string;
  environment_id: string;
  /** The environment's name (`production`). */
  environment: string;
  kind: string;
  name: string;
  spec: Record<string, unknown>;
  labels: Record<string, string>;
  status: { phase: string };
}

/** What a resource tab's component receives. */
export interface ResourceTabProps {
  resource: ResourceRef;
  /** The project's slug (the page's URL). */
  project: string;
  /** Re-reads the resource after the tab changed it. */
  refetch: () => void;
}

/**
 * A tab on a resource's page (spec 046 decision 10). The page shows it for the kinds it names, to
 * people who hold its permission; the tab's own requests are still checked by the API.
 */
export interface ResourceTab {
  /** The URL segment (`/r/:name/<id>`): `[a-z][a-z0-9-]*`, unique across plugins. */
  id: string;
  label: string;
  /** The kinds it applies to (`["app", "job"]`), or `"*"` for every kind. */
  kinds: string[] | "*";
  /** Lower sorts first. Default 100. Overview 10, Logs 30, Variables 60, Settings 100. */
  order?: number;
  /** Declare it with `lazy(() => import("./tabs/…"))`, like a page. */
  component: Component<ResourceTabProps>;
  permission?: string;
  /** Shows the tab only for resources this accepts (a source tab only when one is bound). */
  when?: (resource: ResourceRef) => boolean;
}

/** A button in a resource page's actions bar: it runs something, or opens an in-app path. */
export interface ResourceAction {
  id: string;
  label: string;
  kinds: string[] | "*";
  order?: number;
  run?: (resource: ResourceRef) => void;
  href?: (resource: ResourceRef) => string;
  permission?: string;
  /** Drawn as a destructive action; the handler asks for confirmation itself. */
  destructive?: boolean;
  when?: (resource: ResourceRef) => boolean;
}

/** A card on a project's overview, in order. Resources 10, deployments 20, domains 50. */
/** The server a server-page section is about (the compute plugin's server, as the API lists it). */
export interface ServerRef {
  id: string;
  /** The runner id that selects it: `byo:<id>`. */
  runner: string;
  name: string;
  /** `online`, `offline` or `pending`. */
  status: string;
}

/**
 * A section of a server's page (`/infrastructure/servers/:serverId`), after the page's own (what
 * the server is, its host, its target, its jobs): another plugin's view of that server, such as
 * what discovery found on it. Sections show in `order` (the page's own end before 100).
 */
export interface ServerSection {
  id: string;
  order?: number;
  /** Shown only to people who hold it; the section's own requests are checked by the API. */
  permission?: string;
  component: Component<{ server: ServerRef }>;
}

/**
 * The place a Found page shows (`/discovery/<kind>/<id>`): a server, a cluster, an account at a
 * provider. What a scan found there is the discovery plugin's; a region gets the place only.
 */
export interface FoundPlace {
  /** The discovery source's kind: `node`, `account.digitalocean`. */
  kind: string;
  /** The place's id within its source: a server's, a connection's (`acc_…`). */
  id: string;
  name: string;
}

/** One thing a Found page lists, as a region gets it (the fields every kind has). */
export interface FoundItemRef {
  /** `dsi_…`. */
  id: string;
  /** The item kind: `container`, `cloud.server`, `app.project`. */
  kind: string;
  key: string;
  name: string;
  /** The kind's facts (`one_node`: the server a platform made of it). */
  attrs: Record<string, unknown>;
  /** When it stopped being found; `null` while it is there. */
  gone_at: string | null;
}

/**
 * A card at the head of a Found page, for the places of the source kinds it names (spec 081
 * §11): another plugin's controls for the place itself (an account's state, "Verify").
 */
export interface FoundHeader {
  id: string;
  /** Source kinds, or a prefix ending in `.*` (`account.*`), or `"*"` for every place. */
  sourceKinds: string[] | "*";
  order?: number;
  permission?: string;
  component: Component<{ place: FoundPlace }>;
}

/**
 * What another plugin offers on one found thing, for the item kinds it names (spec 081 §11): a
 * button ("Adopt", "Import") or a chip ("Node: web-1"). It draws on the item's row and in its
 * panel; it may draw nothing for an item it has nothing for.
 */
export interface FoundItemAction {
  id: string;
  /** Item kinds, or a prefix ending in `.*` (`cloud.*`), or `"*"`. */
  kinds: string[] | "*";
  order?: number;
  permission?: string;
  component: Component<{ item: FoundItemRef; place: FoundPlace }>;
}

export interface ProjectCard {
  id: string;
  order?: number;
  component: Component<{ projectId: string }>;
}

/**
 * Another way to start a project, offered on `/projects/new` beside the page's own forms (spec 083
 * plan §8: "From a Git repository"): a link to the plugin's own page, which makes the project
 * there. The projects plugin draws them; the plugin that offers one is never imported by it.
 */
export interface ProjectCreateOption {
  id: string;
  label: string;
  /** One sentence: what starting this way does. */
  description?: string;
  /** The plugin's page that starts the project. */
  href: string;
  /** Lower sits first. Default 100. */
  order?: number;
  /** Offered only to people who hold it. */
  permission?: string;
}

/** A card on the team's Overview: a plugin's summary of what it holds, with a way in. */
export interface OverviewCard {
  id: string;
  /** Lower sits first. Default 100. Projects 10, resources 20, operations 30, servers 40. */
  order?: number;
  /** Wide cards span two columns of the grid. */
  wide?: boolean;
  permission?: string;
  /** Declare it with `lazy(() => import("./overview-card"))`. */
  component: Component;
}

/**
 * One step of the team's getting-started checklist. Whether it is done is derived from facts each
 * time the Overview opens (never stored): `done` asks the API. A step whose `done` fails is left
 * out rather than shown as undone.
 */
export interface ChecklistStep {
  id: string;
  label: string;
  /** One sentence: why, or what it unlocks. */
  description?: string;
  /** Where the step is done. */
  href: string;
  /** Lower sits first. Default 100. */
  order?: number;
  permission?: string;
  done: () => Promise<boolean>;
}

export interface FrontendPlugin {
  id: string;
  name: string;
  routes?: RouteDef[];
  nav?: NavItem[];
  /** Sections of the navigation this plugin adds for its items (see `NAV_SECTIONS`). */
  navSections?: NavSectionDef[];
  /** Scope pickers in the header's breadcrumb (project, environment). */
  scopeSwitchers?: ScopeSwitcher[];
  /** Buttons in the header, right side. */
  headerActions?: Component[];
  /** Entries in the account menu. */
  accountMenu?: { label: string; href: string; order?: number }[];
  /**
   * Cards on a project's overview page (an app project's landing): a component, or one with an
   * order (a bare component sits at 100).
   */
  projectCards?: (Component<{ projectId: string }> | ProjectCard)[];
  /** Other ways to start a project, offered on `/projects/new`. */
  projectCreateOptions?: ProjectCreateOption[];
  /** Cards on the team's Overview. */
  overviewCards?: OverviewCard[];
  /** Steps of the team's getting-started checklist on the Overview. */
  checklist?: ChecklistStep[];
  /** Tabs on a resource's page, for the kinds each names. */
  resourceTabs?: ResourceTab[];
  /** Sections at the end of a server's page (another plugin's view of the server). */
  serverSections?: ServerSection[];
  /** Buttons in a resource page's actions bar. */
  resourceActions?: ResourceAction[];
  /** Cards at the head of a Found page, per source kind. */
  foundHeaders?: FoundHeader[];
  /** Buttons and chips on what a Found page lists, per item kind. */
  foundItemActions?: FoundItemAction[];
  /** Command palette items. */
  commands?: () => CommandItem[];
  /** Server-backed command palette results. */
  commandSearch?: CommandSearch;
  /** Mounted once around the app (providers, listeners). */
  root?: (props: { children: JSX.Element }) => JSX.Element;
  /** The assistant panel (exactly one plugin fills it). */
  assistant?: Component;
}

export function definePlugin(plugin: FrontendPlugin): FrontendPlugin {
  if (!/^[a-z][a-z0-9-]{0,31}$/.test(plugin.id) || plugin.id.endsWith("-")) {
    throw new Error(`invalid plugin id: ${plugin.id}`);
  }
  for (const tab of plugin.resourceTabs ?? []) {
    // A tab's id is a URL segment.
    if (!/^[a-z][a-z0-9-]{0,31}$/.test(tab.id)) {
      throw new Error(`invalid resource tab id: ${plugin.id}/${tab.id}`);
    }
  }
  return plugin;
}

// ── the enabled plugins, for pages that render a region ───────────────────────────────────────

let installed: FrontendPlugin[] = [];

/**
 * Tells the host which plugins the app runs with. The shell calls it once with the list it was
 * given; a page that renders a region (a resource's tabs) reads it back with `installedPlugins`,
 * so plugins still never import each other.
 */
export function installPlugins(plugins: FrontendPlugin[]): void {
  installed = plugins;
}

/** The plugins the app runs with (empty before the shell mounted). */
export function installedPlugins(): FrontendPlugin[] {
  return installed;
}

const applies = (kinds: string[] | "*", kind: string) => kinds === "*" || kinds.includes(kind);

/**
 * The tabs a resource's page shows, in order: those whose kinds include the resource's, whose
 * permission `can` grants and whose `when` accepts it. Two plugins claiming one id is a
 * composition mistake: the first in order keeps it.
 */
export function tabsFor(
  plugins: FrontendPlugin[],
  resource: ResourceRef,
  can: (permission: string) => boolean = () => true,
): ResourceTab[] {
  const seen = new Set<string>();
  return plugins
    .flatMap((p) => p.resourceTabs ?? [])
    .filter(
      (t) =>
        applies(t.kinds, resource.kind) &&
        (!t.permission || can(t.permission)) &&
        (t.when?.(resource) ?? true),
    )
    .sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.label.localeCompare(b.label))
    .filter((t) => !seen.has(t.id) && Boolean(seen.add(t.id)));
}

/** The actions a resource's page offers, in order, by the same rules as `tabsFor`. */
export function actionsFor(
  plugins: FrontendPlugin[],
  resource: ResourceRef,
  can: (permission: string) => boolean = () => true,
): ResourceAction[] {
  const seen = new Set<string>();
  return plugins
    .flatMap((p) => p.resourceActions ?? [])
    .filter(
      (a) =>
        applies(a.kinds, resource.kind) &&
        (!a.permission || can(a.permission)) &&
        (a.when?.(resource) ?? true),
    )
    .sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.label.localeCompare(b.label))
    .filter((a) => !seen.has(a.id) && Boolean(seen.add(a.id)));
}

const byOrder = (a: NavItem, b: NavItem) =>
  (a.order ?? 100) - (b.order ?? 100) || a.label.localeCompare(b.label);

/** All nav items of a group across plugins that are showing (`when`), sorted. */
export function navFor(
  plugins: FrontendPlugin[],
  group: NavGroup,
  scope: NavScope = { projectId: null },
): NavItem[] {
  return plugins
    .flatMap((p) => p.nav ?? [])
    .filter((n) => n.group === group && (n.when?.(scope) ?? true))
    .sort(byOrder);
}

/** How many pinned items the phone's bottom bar holds, next to Search and the menu. */
export const PINNED_MAX = 3;

/** The items a phone's bottom bar shows for a group: the pinned ones that show, in pin order. */
export function pinnedFor(
  plugins: FrontendPlugin[],
  group: NavGroup,
  scope: NavScope = { projectId: null },
): NavItem[] {
  return navFor(plugins, group, scope)
    .filter((n) => typeof n.pin === "number")
    .sort((a, b) => (a.pin ?? 0) - (b.pin ?? 0))
    .slice(0, PINNED_MAX);
}

/** A part of a group as the sidebar draws it: the items at the top (no section), then each section. */
export interface NavPart {
  /** `null` for the items at the top of the group. */
  section: NavSectionDef | null;
  items: NavItem[];
}

/**
 * A group's navigation as a tree: the unsectioned items first, then every section that has a
 * showing item, in the sections' order. Sections are data: the host's `NAV_SECTIONS` plus what
 * plugins declare (a plugin's definition of an id wins over the host's, the first plugin's over
 * a later one's). An item naming a section nobody declared sits at the top.
 */
export function navTree(
  plugins: FrontendPlugin[],
  group: NavGroup,
  scope: NavScope = { projectId: null },
): NavPart[] {
  const sections = new Map<string, NavSectionDef>();
  for (const def of [...plugins.flatMap((p) => p.navSections ?? []), ...NAV_SECTIONS]) {
    if (def.group === group && !sections.has(def.id)) sections.set(def.id, def);
  }
  const top: NavItem[] = [];
  const bySection = new Map<string, NavItem[]>();
  for (const item of navFor(plugins, group, scope)) {
    const section = item.section && sections.has(item.section) ? item.section : null;
    if (section === null) top.push(item);
    else bySection.set(section, [...(bySection.get(section) ?? []), item]);
  }
  const parts: NavPart[] = top.length > 0 ? [{ section: null, items: top }] : [];
  const ordered = [...sections.values()].sort(
    (a, b) => (a.order ?? 500) - (b.order ?? 500) || a.label.localeCompare(b.label),
  );
  for (const section of ordered) {
    const items = bySection.get(section.id);
    if (items) parts.push({ section, items });
  }
  return parts;
}

/** `href` with the project filled in (`:projectId`). */
export function fillHref(href: string, projectId: string | null): string {
  return projectId ? href.replace(":projectId", encodeURIComponent(projectId)) : href;
}

/**
 * The nav item a path belongs to: the one whose `href` (or one of its `match` prefixes) is the
 * longest prefix of the path on a segment boundary. `/` matches only itself. So a project's
 * Overview (`/projects/shop`) is not the current item on `/projects/shop/resources`.
 */
export function activeNavItem(
  items: NavItem[],
  path: string,
  projectId: string | null,
): NavItem | null {
  let best: NavItem | null = null;
  let length = -1;
  for (const item of items) {
    for (const [index, raw] of [item.href, ...(item.match ?? [])].entries()) {
      const prefix = fillHref(raw, projectId);
      const exact = path === prefix;
      // A `match` entry is a prefix as written; an `href` matches itself and what is under it.
      const under =
        prefix !== "/" &&
        (index === 0
          ? path.startsWith(prefix.endsWith("/") ? prefix : `${prefix}/`)
          : path.startsWith(prefix));
      if ((exact || under) && prefix.length > length) {
        best = item;
        length = prefix.length;
      }
    }
  }
  return best;
}

/** The Overview's cards across plugins that `can` allows, in order. */
export function overviewCardsFor(
  plugins: FrontendPlugin[],
  can: (permission: string) => boolean = () => true,
): OverviewCard[] {
  return plugins
    .flatMap((p) => p.overviewCards ?? [])
    .filter((c) => !c.permission || can(c.permission))
    .sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.id.localeCompare(b.id));
}

/** The checklist's steps across plugins that `can` allows, in order. */
export function checklistFor(
  plugins: FrontendPlugin[],
  can: (permission: string) => boolean = () => true,
): ChecklistStep[] {
  return plugins
    .flatMap((p) => p.checklist ?? [])
    .filter((s) => !s.permission || can(s.permission))
    .sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.label.localeCompare(b.label));
}

/** Whether `kind` is one of `kinds`: listed, under a listed `prefix.*`, or `"*"`. */
export function kindMatches(kinds: string[] | "*", kind: string): boolean {
  if (kinds === "*") return true;
  return kinds.some((k) => (k.endsWith(".*") ? kind.startsWith(k.slice(0, -1)) : k === kind));
}

/**
 * The cards a Found page draws at its head for a place of `sourceKind`, in order, those whose
 * permission `can` grants; one id claimed twice keeps the first in order.
 */
export function foundHeadersFor(
  plugins: FrontendPlugin[],
  sourceKind: string,
  can: (permission: string) => boolean = () => true,
): FoundHeader[] {
  const seen = new Set<string>();
  return plugins
    .flatMap((p) => p.foundHeaders ?? [])
    .map((header, index) => ({ header, index }))
    .filter(
      ({ header }) =>
        kindMatches(header.sourceKinds, sourceKind) &&
        (!header.permission || can(header.permission)),
    )
    .sort((a, b) => (a.header.order ?? 100) - (b.header.order ?? 100) || a.index - b.index)
    .map(({ header }) => header)
    .filter((h) => !seen.has(h.id) && Boolean(seen.add(h.id)));
}

/** What a Found page offers on an item of `itemKind`, in order, by the same rules. */
export function foundItemActionsFor(
  plugins: FrontendPlugin[],
  itemKind: string,
  can: (permission: string) => boolean = () => true,
): FoundItemAction[] {
  const seen = new Set<string>();
  return plugins
    .flatMap((p) => p.foundItemActions ?? [])
    .map((action, index) => ({ action, index }))
    .filter(
      ({ action }) =>
        kindMatches(action.kinds, itemKind) && (!action.permission || can(action.permission)),
    )
    .sort((a, b) => (a.action.order ?? 100) - (b.action.order ?? 100) || a.index - b.index)
    .map(({ action }) => action)
    .filter((a) => !seen.has(a.id) && Boolean(seen.add(a.id)));
}

/** The server-page sections the person may see, in order. */
export function serverSectionsFor(
  plugins: FrontendPlugin[],
  can: (permission: string) => boolean = () => true,
): ServerSection[] {
  return plugins
    .flatMap((p) => p.serverSections ?? [])
    .map((section, index) => ({ section, index }))
    .filter(({ section }) => !section.permission || can(section.permission))
    .sort((a, b) => (a.section.order ?? 100) - (b.section.order ?? 100) || a.index - b.index)
    .map(({ section }) => section);
}

/** The project cards across plugins, in order (a bare component sits at 100, in plugin order). */
export function projectCardsFor(plugins: FrontendPlugin[]): Component<{ projectId: string }>[] {
  return plugins
    .flatMap((p) => p.projectCards ?? [])
    .map((card, index) =>
      typeof card === "function"
        ? { order: 100, index, component: card }
        : { order: card.order ?? 100, index, component: card.component },
    )
    .sort((a, b) => a.order - b.order || a.index - b.index)
    .map((card) => card.component);
}

/**
 * The ways to start a project that plugins offer and `can` allows, in order. Two plugins claiming
 * one id is a composition mistake: the first in order keeps it.
 */
export function projectCreateOptionsFor(
  plugins: FrontendPlugin[],
  can: (permission: string) => boolean = () => true,
): ProjectCreateOption[] {
  const seen = new Set<string>();
  return plugins
    .flatMap((p) => p.projectCreateOptions ?? [])
    .filter((o) => !o.permission || can(o.permission))
    .sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.label.localeCompare(b.label))
    .filter((o) => !seen.has(o.id) && Boolean(seen.add(o.id)));
}

/** The header's scope switchers across plugins, in order. */
export function scopeSwitchersFor(plugins: FrontendPlugin[]): ScopeSwitcher[] {
  return plugins
    .flatMap((p) => p.scopeSwitchers ?? [])
    .sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.id.localeCompare(b.id));
}

// ── what the current page tells the shell ─────────────────────────────────────────────────────

const [crumbs, setCrumbs] = createSignal<Crumb[]>([]);
const [projectKind, setProjectKindSignal] = createSignal<{ slug: string; kind: string } | null>(
  null,
);

/** The crumbs the current page added after its nav item (a resource's name), reactive. */
export const pageCrumbs = crumbs;

/**
 * Sets the crumbs that follow the page's nav item in the header's breadcrumb. A page calls it
 * through `useBreadcrumb` (the plugin SDK), which clears them when the page goes.
 */
export function setPageCrumbs(next: Crumb[]): void {
  setCrumbs(next);
}

/**
 * Tells the navigation what kind the project in the URL is (the plugin that lists projects calls
 * it), so items can show only where they apply (`when: (scope) => scope.projectKind !== "app"`).
 */
export function setProjectKind(slug: string, kind: string): void {
  const current = projectKind();
  if (current?.slug !== slug || current.kind !== kind) setProjectKindSignal({ slug, kind });
}

/** The kind of project `slug`, when a plugin has said; reactive. */
export function projectKindOf(slug: string | null): string | undefined {
  const known = projectKind();
  return slug !== null && known?.slug === slug ? known.kind : undefined;
}
