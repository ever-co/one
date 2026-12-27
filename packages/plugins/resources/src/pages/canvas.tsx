import { A, useLiveQuery, useParams, useSearchParams } from "@ever-one/plugin-sdk";
import { buttonVariants, Copyable, EmptyState, Loaded, PageHeader, Sheet } from "@ever-one/ui";
import List from "lucide-solid/icons/list";
import Network from "lucide-solid/icons/network";
import { createEffect, createMemo, createResource, createSignal, For, Show } from "solid-js";
import { type CanvasEdge, type CanvasNode, edgePath, layoutCanvas, SIZE } from "../canvas/layout";
import { resourceHref } from "../form";
import {
  environments,
  KindIcon,
  kindName,
  PhaseBadge,
  PROJECT_NOT_FOUND,
  q,
  type Resource,
  resources,
  topics,
} from "../shared";

/** How each kind of edge is drawn: the words, and the line's dash. */
const LINE: Record<CanvasEdge["why"], { dash?: string; label: string }> = {
  "depends on": { label: "depends on" },
  mounts: { dash: "6 4", label: "mounts" },
  reads: { dash: "2 4", label: "reads" },
};

/** One resource's sheet: what it is, what it points at and what points at it, and its page. */
function NodeSheet(props: {
  node: CanvasNode | null;
  edges: CanvasEdge[];
  nameOf: (id: string) => string;
  slug: string;
  environment: string;
  onClose: () => void;
}) {
  return (
    <Show when={props.node}>
      {(node) => {
        const r = () => node().resource as Resource;
        const out = () => props.edges.filter((e) => e.from === r().id);
        const into = () => props.edges.filter((e) => e.to === r().id);
        return (
          <Sheet
            open
            onOpenChange={(open) => {
              if (!open) props.onClose();
            }}
            title={r().name}
            description={`${kindName(r().kind)} in ${props.environment}`}
          >
            <div class="space-y-5 text-sm">
              <div class="flex flex-wrap items-center gap-2">
                <PhaseBadge phase={r().status.phase} />
                <Copyable value={r().id} label="Copy the resource id" />
              </div>
              <div>
                <h3 class="mb-1 text-xs font-medium text-muted-foreground">It points at</h3>
                <Show
                  when={out().length > 0}
                  fallback={<p class="text-muted-foreground">Nothing its spec names.</p>}
                >
                  <ul class="space-y-0.5">
                    <For each={out()}>
                      {(e) => (
                        <li>
                          {LINE[e.why].label} <strong>{props.nameOf(e.to)}</strong>
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
              </div>
              <div>
                <h3 class="mb-1 text-xs font-medium text-muted-foreground">Points at it</h3>
                <Show
                  when={into().length > 0}
                  fallback={<p class="text-muted-foreground">No other resource's spec names it.</p>}
                >
                  <ul class="space-y-0.5">
                    <For each={into()}>
                      {(e) => (
                        <li>
                          <strong>{props.nameOf(e.from)}</strong> {LINE[e.why].label} it
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
              </div>
              <A
                href={resourceHref(props.slug, props.environment, r().name)}
                class={buttonVariants({ variant: "secondary" })}
              >
                Open its page
              </A>
            </div>
          </Sheet>
        );
      }}
    </Show>
  );
}

function Canvas(props: { slug: string; environment: string }) {
  const [list, { refetch }] = useLiveQuery(
    () => resources(props.slug, { environment: props.environment }),
    topics,
  );
  const [open, setOpen] = createSignal<CanvasNode | null>(null);
  return (
    <Loaded resource={list} subject="resources" onRetry={refetch} notFound={PROJECT_NOT_FOUND}>
      {(items) => {
        const layout = createMemo(() => layoutCanvas(items()));
        const byId = createMemo(() => new Map(layout().nodes.map((n) => [n.resource.id, n])));
        const nameOf = (id: string) => byId().get(id)?.resource.name ?? id;
        return (
          <Show
            when={layout().nodes.length > 0}
            fallback={
              <EmptyState
                icon={<Network class="h-5 w-5" />}
                title={`Nothing in ${props.environment} yet`}
                description="The canvas draws the resources of one environment and what their specs say they depend on, mount and read."
                action={
                  <A
                    href={`/projects/${q(props.slug)}/resources?env=${q(props.environment)}`}
                    class={buttonVariants()}
                  >
                    Add a resource
                  </A>
                }
                local={`ever-one resources list --project ${props.slug} --environment ${props.environment}`}
              />
            }
          >
            <p class="mb-3 flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted-foreground">
              <span>Lines, from what the specs state:</span>
              <For each={Object.entries(LINE)}>
                {([, line]) => (
                  <span class="inline-flex items-center gap-1.5">
                    <svg width="28" height="8" aria-hidden="true">
                      <line
                        x1="0"
                        y1="4"
                        x2="28"
                        y2="4"
                        class="stroke-border-strong"
                        stroke-width="1.5"
                        stroke-dasharray={line.dash}
                      />
                    </svg>
                    {line.label}
                  </span>
                )}
              </For>
            </p>
            {/* The canvas scrolls inside its frame; the frame takes focus so the keyboard scrolls it too. */}
            <section
              aria-label={`Resources in ${props.environment}`}
              // biome-ignore lint/a11y/noNoninteractiveTabindex: a scrolling region must be reachable from the keyboard
              tabIndex={0}
              class="overflow-auto rounded-lg border border-border bg-surface-secondary/30 p-4 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <div
                class="relative"
                style={{ width: `${layout().width}px`, height: `${layout().height}px` }}
              >
                <For each={layout().columns}>
                  {(column) => (
                    <p
                      class="absolute top-0 text-[11px] font-semibold uppercase tracking-wide text-muted-foreground"
                      style={{ left: `${column.x}px` }}
                    >
                      {column.label}
                    </p>
                  )}
                </For>
                <svg
                  class="pointer-events-none absolute inset-0 overflow-visible"
                  width={layout().width}
                  height={layout().height}
                  aria-hidden="true"
                >
                  <defs>
                    <marker
                      id="canvas-arrow"
                      viewBox="0 0 8 8"
                      refX="8"
                      refY="4"
                      markerWidth="7"
                      markerHeight="7"
                      orient="auto-start-reverse"
                    >
                      <path d="M0 0 L8 4 L0 8 z" class="fill-border-strong" />
                    </marker>
                  </defs>
                  <For each={layout().edges}>
                    {(edge) => (
                      <Show when={byId().get(edge.from) && byId().get(edge.to)}>
                        <path
                          d={edgePath(
                            byId().get(edge.from) as CanvasNode,
                            byId().get(edge.to) as CanvasNode,
                          )}
                          fill="none"
                          class="stroke-border-strong"
                          stroke-width="1.5"
                          stroke-dasharray={LINE[edge.why].dash}
                          marker-end="url(#canvas-arrow)"
                        />
                      </Show>
                    )}
                  </For>
                </svg>
                <For each={layout().nodes}>
                  {(node) => (
                    <button
                      type="button"
                      class="absolute flex flex-col items-start gap-1 rounded-lg border border-border bg-surface p-2.5 text-left shadow-sm transition-colors hover:border-primary/60 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                      style={{
                        left: `${node.x}px`,
                        top: `${node.y}px`,
                        width: `${SIZE.width}px`,
                        height: `${SIZE.height}px`,
                      }}
                      onClick={() => setOpen(node)}
                    >
                      <span class="flex w-full min-w-0 items-center gap-1.5 text-sm font-medium">
                        <KindIcon kind={node.resource.kind} class="h-4 w-4 shrink-0" />
                        <span class="truncate">{node.resource.name}</span>
                        <span class="ml-auto shrink-0 text-[11px] font-normal text-muted-foreground">
                          {kindName(node.resource.kind)}
                        </span>
                      </span>
                      <PhaseBadge phase={node.resource.status.phase} />
                    </button>
                  )}
                </For>
              </div>
              {/* The lines in words, for screen readers. */}
              <Show when={layout().edges.length > 0}>
                <ul class="sr-only">
                  <For each={layout().edges}>
                    {(e) => (
                      <li>
                        {nameOf(e.from)} {LINE[e.why].label} {nameOf(e.to)}
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </section>
            <NodeSheet
              node={open()}
              edges={layout().edges}
              nameOf={nameOf}
              slug={props.slug}
              environment={props.environment}
              onClose={() => setOpen(null)}
            />
          </Show>
        );
      }}
    </Loaded>
  );
}

// ── /projects/:projectId/canvas ─────────────────────────────────────────────

/**
 * The read-only canvas: one environment's resources as nodes in columns (apps and sites, jobs,
 * data), with the lines their specs state. A node opens a sheet; the list is one click away. Saved
 * layouts, groups and drawing edges come with H25's canvas.
 */
export default function CanvasPage() {
  const params = useParams<{ projectId: string }>();
  const [search, setSearch] = useSearchParams<{ env?: string }>();
  const [envs] = createResource(
    () => params.projectId,
    (slug) => environments(slug).catch(() => []),
  );
  // The header's environment, or the project's production (or first) one.
  const environment = () => {
    if (typeof search.env === "string" && search.env) return search.env;
    const list = envs() ?? [];
    return list.find((e) => e.kind === "production")?.name ?? list[0]?.name ?? "";
  };
  // The canvas draws one environment: put the one it chose in the address, so the header says it.
  createEffect(() => {
    const chosen = environment();
    if (chosen && search.env !== chosen) setSearch({ env: chosen }, { replace: true });
  });
  return (
    <>
      <PageHeader
        docs="platform/resources"
        title="Canvas"
        description="One environment's resources, and what their specs say they depend on, mount and read. Pick the environment in the header."
        icon={<Network class="h-4 w-4" />}
        actions={
          <A
            href={`/projects/${q(params.projectId)}/resources${environment() ? `?env=${q(environment())}` : ""}`}
            class={buttonVariants({ variant: "secondary" })}
          >
            <List class="h-4 w-4" /> As a list
          </A>
        }
      />
      <Show
        when={environment()}
        keyed
        fallback={
          <Show when={envs.state === "ready"}>
            <EmptyState
              icon={<Network class="h-5 w-5" />}
              title="No environments yet"
              description="Resources live in an environment; the canvas draws one."
              action={
                <A href={`/projects/${q(params.projectId)}/environments`} class={buttonVariants()}>
                  Open environments
                </A>
              }
            />
          </Show>
        }
      >
        {(env) => <Canvas slug={params.projectId} environment={env} />}
      </Show>
    </>
  );
}
