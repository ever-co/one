/**
 * Renders a framework view (kit 0.3.0, all 22 node kinds) as Ever One components.
 *
 * Pure: the output is a function of the nodes and the {@link RenderContext}; no fetching, no
 * state, no router context (plain anchors — the app's router takes same-origin clicks). Every
 * string is a text node (Solid escapes it); nothing is ever set as HTML, and no attribute is taken
 * from the view except a link that passed `safeHref`. An unknown kind renders a neutral block.
 */
import {
  Alert,
  Badge,
  buttonVariants,
  Card,
  CardContent,
  CardHeader,
  CardTitle,
  cn,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import ArrowDown from "lucide-solid/icons/arrow-down";
import ArrowRight from "lucide-solid/icons/arrow-right";
import ArrowUp from "lucide-solid/icons/arrow-up";
import ExternalLink from "lucide-solid/icons/external-link";
import Lock from "lucide-solid/icons/lock";
import ScrollText from "lucide-solid/icons/scroll-text";
import Settings2 from "lucide-solid/icons/settings-2";
import SquareTerminal from "lucide-solid/icons/square-terminal";
import { type Component, For, type JSX, Match, Show, Switch } from "solid-js";
import { Dynamic } from "solid-js/web";
import {
  actionRoute,
  alertTone,
  badgeTone,
  brief,
  buttonVariant,
  children,
  columns,
  groupBy,
  headingLevel,
  isKnownKind,
  type NodeKind,
  type NodeOf,
  panelLabel,
  plain,
  records,
  shownValue,
  statusTone,
  str,
  summarize,
  type Target,
  target,
  type UnknownNode,
  type ViewNode,
} from "./model";

/** What a view needs from the page around it. */
export interface RenderContext {
  /** The project's slug: links to Ever One's own console, logs and settings. */
  slug: string;
  /** The route on screen; a bare `?query` link resolves against it. */
  route: string;
  /** This page's URL for another route of the app. */
  href: (route: string) => string;
}

/** Deeper than the server allows (32): stop rather than recurse without end. */
const MAX_DEPTH = 40;

type Props<K extends NodeKind> = { node: NodeOf<K>; ctx: RenderContext; depth: number };

const project = (ctx: RenderContext) => `/projects/${encodeURIComponent(ctx.slug)}`;

// ── building blocks ─────────────────────────────────────────────────────────

/** The nodes of a list field, each rendered by kind. */
export function ViewNodes(props: { nodes: unknown; ctx: RenderContext; depth?: number }) {
  const depth = () => props.depth ?? 0;
  return (
    <Show
      when={depth() <= MAX_DEPTH}
      fallback={<Unsupported node={{ kind: "nested too deeply" }} />}
    >
      <For each={children(props.nodes)}>
        {(node) => <NodeView node={node} ctx={props.ctx} depth={depth() + 1} />}
      </For>
    </Show>
  );
}

/** Nodes stacked vertically, as a view's body is. */
function Stack(props: { nodes: unknown; ctx: RenderContext; depth: number; class?: string }) {
  return (
    <div class={cn("space-y-4", props.class)}>
      <ViewNodes nodes={props.nodes} ctx={props.ctx} depth={props.depth} />
    </div>
  );
}

/**
 * A link from the view: a route of the app stays in this dashboard, another site opens in a new
 * tab, and an unsafe link is shown as plain text.
 */
function Linked(props: {
  href: unknown;
  ctx: RenderContext;
  class?: string;
  children: JSX.Element;
  /** The "opens elsewhere" icon on links to other sites; default on. */
  icon?: boolean;
}) {
  const to = (): Target | null => target(props.href, props.ctx.route);
  /** A route of the app (this dashboard's own URL for it) or a fragment of this page. */
  const here = () => {
    const t = to();
    if (t?.kind === "route") return props.ctx.href(t.route);
    return t?.kind === "anchor" ? t.href : null;
  };
  const elsewhere = () => {
    const t = to();
    return t?.kind === "external" ? t.href : null;
  };
  return (
    <Switch
      fallback={
        <span class={props.class} title="Link not shown: not a safe address">
          {props.children}
        </span>
      }
    >
      <Match when={here()}>
        {(href) => (
          <a class={props.class} href={href()}>
            {props.children}
          </a>
        )}
      </Match>
      <Match when={elsewhere()}>
        {(href) => (
          <a
            class={props.class}
            href={href()}
            target={href().toLowerCase().startsWith("mailto:") ? undefined : "_blank"}
            rel="noopener noreferrer"
          >
            {props.children}
            <Show when={props.icon !== false}>
              <ExternalLink class="ml-1 inline h-3 w-3 align-[-1px]" aria-hidden="true" />
            </Show>
          </a>
        )}
      </Match>
    </Switch>
  );
}

const linkClass = "text-primary underline-offset-4 hover:underline";

// ── the 22 kinds ────────────────────────────────────────────────────────────

const HEADING: Record<1 | 2 | 3, { tag: string; class: string }> = {
  1: { tag: "h2", class: "text-xl font-semibold tracking-tight" },
  2: { tag: "h3", class: "text-lg font-semibold" },
  3: { tag: "h4", class: "text-base font-semibold" },
};

function Heading(props: Props<"heading">) {
  const h = () => HEADING[headingLevel(props.node.level)];
  return (
    <Dynamic component={h().tag} class={h().class}>
      {str(props.node.text)}
    </Dynamic>
  );
}

function Text(props: Props<"text">) {
  return <p class="whitespace-pre-line text-sm">{str(props.node.text)}</p>;
}

function Link(props: Props<"link">) {
  return (
    <p class="text-sm">
      <Linked href={props.node.href} ctx={props.ctx} class={linkClass}>
        {str(props.node.label) || str(props.node.href)}
      </Linked>
    </p>
  );
}

function Field(props: Props<"field">) {
  return (
    <div class="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1 text-sm">
      <span class="text-muted-foreground">{str(props.node.label)}</span>
      <span class="min-w-0 break-words font-medium">{plain(props.node.value)}</span>
    </div>
  );
}

function List(props: Props<"list">) {
  return (
    <ul class="list-disc space-y-2 pl-5 text-sm">
      <For each={children(props.node.items)}>
        {(node) => (
          <li>
            <NodeView node={node} ctx={props.ctx} depth={props.depth + 1} />
          </li>
        )}
      </For>
    </ul>
  );
}

function CardBlock(props: Props<"card">) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>{str(props.node.title)}</CardTitle>
      </CardHeader>
      <CardContent>
        <Stack nodes={props.node.body} ctx={props.ctx} depth={props.depth} />
      </CardContent>
    </Card>
  );
}

function BadgeBlock(props: Props<"badge">) {
  return (
    <div>
      <Badge tone={badgeTone(props.node.tone)}>{str(props.node.text)}</Badge>
    </div>
  );
}

function ConsoleMount(props: Props<"console-mount">) {
  return (
    <div class="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-border p-4">
      <div class="min-w-0">
        <p class="text-sm font-medium">Console</p>
        <p class="text-xs text-muted-foreground">
          {str(props.node.projectName) || "This project"} runs its console in Ever One.
        </p>
      </div>
      <a
        href={`/console/${encodeURIComponent(props.ctx.slug)}`}
        class={buttonVariants({ variant: "secondary", size: "sm" })}
      >
        <SquareTerminal class="h-4 w-4" /> Open the console
      </a>
    </div>
  );
}

function Action(props: Props<"action">) {
  const route = () => actionRoute(props.node.route);
  return (
    <div>
      <Show
        when={route()}
        fallback={
          <span
            class={cn(buttonVariants({ variant: "secondary", size: "sm" }), "opacity-50")}
            title="Not an internal route"
          >
            {str(props.node.label)}
          </span>
        }
      >
        {(r) => (
          <a
            href={props.ctx.href(r())}
            class={buttonVariants({ variant: "secondary", size: "sm" })}
          >
            {str(props.node.label)}
          </a>
        )}
      </Show>
    </div>
  );
}

function Section(props: Props<"section">) {
  return (
    <section class="space-y-3">
      <Show when={str(props.node.title) || str(props.node.description)}>
        <div>
          <Show when={str(props.node.title)}>
            <h3 class="text-base font-semibold">{str(props.node.title)}</h3>
          </Show>
          <Show when={str(props.node.description)}>
            <p class="text-sm text-muted-foreground">{str(props.node.description)}</p>
          </Show>
        </div>
      </Show>
      <Stack nodes={props.node.body} ctx={props.ctx} depth={props.depth} />
    </section>
  );
}

const GRID: Record<1 | 2 | 3, string> = {
  1: "grid-cols-1",
  2: "grid-cols-1 sm:grid-cols-2",
  3: "grid-cols-1 sm:grid-cols-2 xl:grid-cols-3",
};

function Grid(props: Props<"grid">) {
  return (
    <div class={cn("grid gap-4", GRID[columns(props.node.columns)])}>
      <For each={children(props.node.items)}>
        {(node) => (
          <div class="min-w-0">
            <NodeView node={node} ctx={props.ctx} depth={props.depth + 1} />
          </div>
        )}
      </For>
    </div>
  );
}

function DetailList(props: Props<"detail-list">) {
  return (
    <dl class="divide-y divide-border rounded-lg border border-border text-sm">
      <For each={records(props.node.rows)}>
        {(row) => (
          <div class="flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1 px-3 py-2">
            <dt class="text-muted-foreground">{str(row.label)}</dt>
            <dd class="min-w-0 break-words text-right font-medium">
              <Show when={row.href !== undefined && row.href !== null} fallback={plain(row.value)}>
                <Linked href={row.href} ctx={props.ctx} class={linkClass}>
                  {plain(row.value)}
                </Linked>
              </Show>
            </dd>
          </div>
        )}
      </For>
    </dl>
  );
}

function StatusBadge(props: Props<"status-badge">) {
  return (
    <div>
      <Badge tone={statusTone(props.node.status)}>
        {str(props.node.label) || str(props.node.status)}
      </Badge>
    </div>
  );
}

function AlertBlock(props: Props<"alert">) {
  return (
    <Alert tone={alertTone(props.node.tone)} title={str(props.node.title)}>
      <Show when={str(props.node.body)}>
        <p class="mt-1 whitespace-pre-line">{str(props.node.body)}</p>
      </Show>
    </Alert>
  );
}

function ButtonLink(props: Props<"button-link">) {
  const cls = () => buttonVariants({ variant: buttonVariant(props.node.variant), size: "sm" });
  return (
    <div>
      {/* Another site always opens in a new tab, `external` or not; an app route stays here. */}
      <Linked href={props.node.href} ctx={props.ctx} class={cls()}>
        {str(props.node.label)}
      </Linked>
    </div>
  );
}

/** Facts as a two-column list. */
function Facts(props: { data: unknown; limit?: number }) {
  const summary = () => summarize(props.data, props.limit);
  return (
    <Show
      when={summary().facts.length > 0}
      fallback={<p class="text-xs text-muted-foreground">Nothing to show.</p>}
    >
      <dl class="grid grid-cols-[minmax(0,auto)_minmax(0,1fr)] gap-x-4 gap-y-1 text-xs">
        <For each={summary().facts}>
          {(fact) => (
            <>
              <dt class="truncate font-mono text-muted-foreground">{fact.key}</dt>
              <dd class="min-w-0 break-words">{fact.text}</dd>
            </>
          )}
        </For>
      </dl>
      <Show when={summary().more > 0}>
        <p class="mt-1 text-xs text-muted-foreground">and {summary().more} more</p>
      </Show>
    </Show>
  );
}

function ConsolePanel(props: Props<"console-v2-panel">) {
  const label = () => panelLabel(props.node.panel);
  return (
    <Card>
      <CardHeader>
        <div class="flex items-center justify-between gap-3">
          <CardTitle>{label()}</CardTitle>
          <Badge>Console</Badge>
        </div>
      </CardHeader>
      <CardContent class="space-y-3">
        <Facts data={props.node.data} />
        <a
          href={`/console/${encodeURIComponent(props.ctx.slug)}`}
          class="inline-flex items-center gap-1 text-xs text-primary hover:underline"
        >
          <SquareTerminal class="h-3 w-3" /> Open the console
        </a>
      </CardContent>
    </Card>
  );
}

function ConnectionPanel(props: Props<"connection-panel">) {
  const affordances = () => (Array.isArray(props.node.affordances) ? props.node.affordances : []);
  return (
    <Card>
      <CardHeader>
        <div class="flex items-center justify-between gap-3">
          <CardTitle>Connection</CardTitle>
          <Badge tone="info">{props.node.scope === "workspace" ? "Team" : "Project"}</Badge>
        </div>
      </CardHeader>
      <CardContent class="space-y-3">
        <Facts data={props.node.connection} limit={12} />
        <Show when={affordances().length > 0}>
          <div>
            <p class="mb-1 text-xs font-medium">The app can</p>
            <ul class="flex flex-wrap gap-1.5">
              <For each={affordances()}>
                {(a) => (
                  <li>
                    <Badge>{brief(a, 60)}</Badge>
                  </li>
                )}
              </For>
            </ul>
          </div>
        </Show>
        <p class="text-xs text-muted-foreground">
          Read-only here. Connections change in this project's settings in Ever One.{" "}
          <a
            href={`${project(props.ctx)}?tab=settings`}
            class="inline-flex items-center gap-1 text-primary hover:underline"
          >
            <Settings2 class="h-3 w-3" /> Project settings
          </a>
        </p>
      </CardContent>
    </Card>
  );
}

function Nav(props: Props<"nav">) {
  const groups = () => groupBy(records(props.node.items), (item) => str(item.group) || null);
  return (
    <nav aria-label="Section" class="flex flex-wrap items-start gap-x-6 gap-y-2">
      <For each={groups()}>
        {([group, items]) => (
          <div class="space-y-1">
            <Show when={group}>
              <p class="text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
                {group}
              </p>
            </Show>
            <ul class="flex flex-wrap gap-1">
              <For each={items}>
                {(item) => (
                  <li>
                    <Linked
                      href={item.href}
                      ctx={props.ctx}
                      icon={false}
                      class={cn(
                        "inline-flex rounded-md px-3 py-1.5 text-sm",
                        item.active === true
                          ? "bg-surface-secondary font-medium text-foreground"
                          : "text-muted-foreground hover:bg-surface-secondary hover:text-foreground",
                      )}
                    >
                      {str(item.label)}
                    </Linked>
                  </li>
                )}
              </For>
            </ul>
          </div>
        )}
      </For>
    </nav>
  );
}

function TableBlock(props: Props<"table">) {
  const cols = () =>
    records(props.node.columns).map((c) => ({ key: str(c.key), label: str(c.label) }));
  const rows = () => records(props.node.rows);
  const hrefs = () => (Array.isArray(props.node.rowHref) ? props.node.rowHref : []);
  return (
    <Show
      when={rows().length > 0}
      fallback={
        <p class="rounded-lg border border-border px-3 py-6 text-center text-sm text-muted-foreground">
          {str(props.node.emptyText) || "Nothing here yet."}
        </p>
      }
    >
      <Table>
        <THead>
          <tr>
            {/* A column without a label (an actions column) still names itself to screen readers. */}
            <For each={cols()}>
              {(c) => <Th>{c.label || <span class="sr-only">{c.key}</span>}</Th>}
            </For>
          </tr>
        </THead>
        <tbody>
          <For each={rows()}>
            {(row, i) => (
              <Tr>
                <For each={cols()}>
                  {(c, j) => (
                    <Td>
                      <Show
                        when={j() === 0 && hrefs()[i()] !== undefined && hrefs()[i()] !== null}
                        fallback={plain(row[c.key])}
                      >
                        <Linked href={hrefs()[i()]} ctx={props.ctx} class={linkClass}>
                          {plain(row[c.key])}
                        </Linked>
                      </Show>
                    </Td>
                  )}
                </For>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
    </Show>
  );
}

function KeyValue(props: Props<"key-value">) {
  return (
    <dl class="grid grid-cols-[minmax(0,auto)_minmax(0,1fr)] gap-x-4 gap-y-1.5 rounded-lg border border-border px-3 py-2 text-sm">
      <For each={records(props.node.rows)}>
        {(row) => (
          <>
            <dt class="truncate font-mono text-xs text-muted-foreground">{str(row.key)}</dt>
            <dd class="min-w-0 break-all font-mono text-xs">
              <Show when={row.masked === true} fallback={shownValue(row)}>
                <span class="inline-flex items-center gap-1" title="Hidden">
                  <Lock class="h-3 w-3 text-muted-foreground" aria-hidden="true" />
                  {shownValue(row)}
                  <span class="sr-only">(hidden)</span>
                </span>
              </Show>
            </dd>
          </>
        )}
      </For>
    </dl>
  );
}

function LogStream(props: Props<"log-stream">) {
  return (
    <div class="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-border p-4">
      <p class="flex items-center gap-2 text-sm">
        <ScrollText class="h-4 w-4 text-muted-foreground" />
        This app's live output is in Ever One's logs.
      </p>
      <a
        href={`${project(props.ctx)}/logs`}
        class={buttonVariants({ variant: "secondary", size: "sm" })}
      >
        Open logs
      </a>
    </div>
  );
}

const DELTA = { up: ArrowUp, down: ArrowDown, flat: ArrowRight } as const;

function Metric(props: Props<"metric">) {
  const delta = () => {
    const d = props.node.delta;
    if (typeof d !== "object" || d === null) return null;
    const direction = d.direction === "up" || d.direction === "down" ? d.direction : "flat";
    return { icon: DELTA[direction], text: plain(d.value), direction };
  };
  return (
    <div class="rounded-xl border border-border bg-card px-3 py-3">
      <p class="text-xs text-muted-foreground">{str(props.node.label)}</p>
      <div class="mt-1 flex items-baseline gap-2">
        <span class="text-xl font-semibold tracking-tight tabular-nums">
          {plain(props.node.value)}
        </span>
        <Show when={delta()}>
          {(d) => (
            <span
              class="inline-flex items-center gap-0.5 text-xs text-muted-foreground"
              title={`Change: ${d().direction}`}
            >
              <Dynamic component={d().icon} class="h-3 w-3" aria-hidden="true" />
              {d().text}
            </span>
          )}
        </Show>
      </div>
    </div>
  );
}

/** What a kind this page does not know renders as (the server should never send one). */
function Unsupported(props: { node: UnknownNode }) {
  return (
    <div class="rounded-lg border border-dashed border-border px-3 py-2 text-xs text-muted-foreground">
      Unsupported block
      <Show when={str(props.node.kind)}>
        <span class="ml-1 font-mono">({str(props.node.kind)})</span>
      </Show>
    </div>
  );
}

// ── dispatch ────────────────────────────────────────────────────────────────

const RENDERERS: { [K in NodeKind]: Component<Props<K>> } = {
  heading: Heading,
  text: Text,
  link: Link,
  field: Field,
  list: List,
  card: CardBlock,
  badge: BadgeBlock,
  "console-mount": ConsoleMount,
  action: Action,
  section: Section,
  grid: Grid,
  "detail-list": DetailList,
  "status-badge": StatusBadge,
  alert: AlertBlock,
  "button-link": ButtonLink,
  "console-v2-panel": ConsolePanel,
  "connection-panel": ConnectionPanel,
  nav: Nav,
  table: TableBlock,
  "key-value": KeyValue,
  "log-stream": LogStream,
  metric: Metric,
};

/** One node, by its kind. */
export function NodeView(props: {
  node: ViewNode | UnknownNode;
  ctx: RenderContext;
  depth: number;
}) {
  const render = (): Component<{
    node: ViewNode | UnknownNode;
    ctx: RenderContext;
    depth: number;
  }> => {
    const kind = props.node.kind;
    if (props.depth > MAX_DEPTH || !isKnownKind(kind)) return Unsupported;
    return RENDERERS[kind] as Component<{
      node: ViewNode | UnknownNode;
      ctx: RenderContext;
      depth: number;
    }>;
  };
  return <Dynamic component={render()} node={props.node} ctx={props.ctx} depth={props.depth} />;
}
