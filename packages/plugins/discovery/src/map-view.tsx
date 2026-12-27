/**
 * The map of what talks to what at one place (spec 080 decision 28): three columns, sites →
 * services and containers → databases and caches, from the links the scan found. A click opens the
 * thing's panel; pointing at one (or focusing it) lights the path through it. On a wide screen
 * lines join the columns; on a phone the columns stack and each card says what it is connected to
 * in words, so nothing depends on the lines.
 */
import { Button, cn, EmptyState } from "@ever-one/ui";
import Network from "lucide-solid/icons/network";
import {
  createEffect,
  createMemo,
  createSignal,
  ErrorBoundary,
  For,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import {
  connectionWords,
  MAP_COLUMNS,
  type MapNode,
  mapOf,
  type PlaceMap,
  pathThrough,
} from "./map";
import { type Item, type Kind, nameOf, whatItIs } from "./model";
import { Guard, ItemState, Words } from "./parts";

/** One line between two cards, in the map's own coordinates. */
interface Line {
  id: string;
  d: string;
  from: string;
  to: string;
}

/** The lines of `map` between the cards drawn in `box` (none when a card has no size yet). */
function linesOf(map: PlaceMap, box: HTMLElement): Line[] {
  const origin = box.getBoundingClientRect();
  const cards = new Map<string, DOMRect>();
  for (const el of box.querySelectorAll<HTMLElement>("[data-map-node]")) {
    const key = el.dataset.mapNode;
    if (key) cards.set(key, el.getBoundingClientRect());
  }
  const out: Line[] = [];
  for (const e of map.edges) {
    const a = cards.get(e.from);
    const b = cards.get(e.to);
    if (!a || !b || a.width === 0 || b.width === 0) continue;
    // Only between columns that sit side by side (a stacked phone layout draws none).
    if (b.left <= a.right) continue;
    const x1 = a.right - origin.left;
    const y1 = a.top + a.height / 2 - origin.top;
    const x2 = b.left - origin.left;
    const y2 = b.top + b.height / 2 - origin.top;
    const bend = Math.max(24, (x2 - x1) / 2);
    out.push({
      id: `${e.from}\u0000${e.to}`,
      d: `M ${x1} ${y1} C ${x1 + bend} ${y1}, ${x2 - bend} ${y2}, ${x2} ${y2}`,
      from: e.from,
      to: e.to,
    });
  }
  return out;
}

function Card(props: {
  node: MapNode;
  map: PlaceMap;
  kinds: Kind[];
  lit: boolean;
  dim: boolean;
  onOpen: (item: Item) => void;
  onPoint: (key: string | null) => void;
}) {
  const connections = () => connectionWords(props.map, props.node.key);
  return (
    <button
      type="button"
      data-map-node={props.node.key}
      class={cn(
        "block w-full rounded-lg border bg-card px-3 py-2.5 text-left text-sm transition focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none",
        props.lit
          ? "border-primary ring-1 ring-primary/30"
          : "border-border hover:border-primary/40",
        props.dim && "opacity-50",
      )}
      onClick={() => props.onOpen(props.node.item)}
      onMouseEnter={() => props.onPoint(props.node.key)}
      onMouseLeave={() => props.onPoint(null)}
      onFocus={() => props.onPoint(props.node.key)}
      onBlur={() => props.onPoint(null)}
    >
      <span class="flex items-start justify-between gap-2">
        <span class="min-w-0">
          <span class="block truncate font-medium">
            <Words value={nameOf(props.node.item)} />
          </span>
          <span class="block truncate text-xs text-muted-foreground">
            <Words value={whatItIs(props.node.item, props.kinds)} />
          </span>
        </span>
        <span class="shrink-0">
          <ItemState item={props.node.item} />
        </span>
      </span>
      <Show when={props.node.members.length > 0}>
        <span class="mt-2 block border-t border-border pt-1.5 text-xs text-muted-foreground">
          With <Words value={props.node.members.map((m) => nameOf(m)).join(", ")} />
        </span>
      </Show>
      <Show when={connections().length > 0}>
        <span class="mt-1.5 block text-xs text-muted-foreground" data-connections>
          <Words value={connections().join(" · ")} />
        </span>
      </Show>
    </button>
  );
}

function MapBody(props: { items: Item[]; kinds: Kind[]; onOpen: (item: Item) => void }) {
  const map = createMemo(() => mapOf(props.items));
  const [pointed, setPointed] = createSignal<string | null>(null);
  const lit = createMemo(() => {
    const at = pointed();
    return at ? pathThrough(map(), at) : null;
  });
  const [lines, setLines] = createSignal<Line[]>([]);
  let box: HTMLDivElement | undefined;
  const measure = () => {
    if (box) setLines(linesOf(map(), box));
  };
  onMount(() => {
    measure();
    const again = () => measure();
    window.addEventListener("resize", again);
    onCleanup(() => window.removeEventListener("resize", again));
    if (typeof ResizeObserver !== "undefined" && box) {
      const watch = new ResizeObserver(again);
      watch.observe(box);
      onCleanup(() => watch.disconnect());
    }
  });
  // The cards change with the list: measure again once they are drawn.
  createEffect(() => {
    map();
    queueMicrotask(measure);
  });
  const empty = () => Object.values(map().columns).every((c) => c.length === 0);
  const onPath = (line: Line) => {
    const on = lit();
    return Boolean(on?.has(line.from) && on.has(line.to));
  };

  return (
    <Show
      when={!empty()}
      fallback={
        <EmptyState
          icon={<Network class="h-5 w-5" />}
          title="Nothing to map yet"
          description="The map shows sites, the services they send traffic to and the databases those use. This place's scan found none of them, or no links between them."
          docs={{ page: "platform/discovery" }}
        />
      }
    >
      <p class="mb-4 text-sm text-muted-foreground">
        Drawn from what the scan found: which site sends traffic to which service, and which
        database or cache each one runs with. Point at a card to follow its path; open it for the
        details.
      </p>
      <div ref={box} class="relative" data-map>
        <svg
          class="pointer-events-none absolute inset-0 hidden h-full w-full md:block"
          aria-hidden="true"
        >
          <For each={lines()}>
            {(line) => (
              <path
                d={line.d}
                fill="none"
                stroke="currentColor"
                stroke-width="1.5"
                data-map-line
                class={cn(
                  "transition-opacity",
                  onPath(line) ? "text-primary" : "text-border-strong",
                  lit() !== null && !onPath(line) && "opacity-40",
                )}
              />
            )}
          </For>
        </svg>
        <div class="relative grid grid-cols-1 gap-6 md:grid-cols-3 md:gap-10">
          <For each={MAP_COLUMNS}>
            {(column) => (
              <section aria-label={column.title} data-map-column={column.id}>
                <h3 class="mb-2 text-xs font-medium tracking-wide text-subtle-foreground uppercase">
                  {column.title}{" "}
                  <span class="tabular-nums">({map().columns[column.id].length})</span>
                </h3>
                <Show
                  when={map().columns[column.id].length > 0}
                  fallback={<p class="text-sm text-muted-foreground">None found.</p>}
                >
                  <ul class="space-y-2">
                    <For each={map().columns[column.id]}>
                      {(node) => (
                        <li>
                          <Guard itemKey={node.key}>
                            <Card
                              node={node}
                              map={map()}
                              kinds={props.kinds}
                              lit={lit()?.has(node.key) ?? false}
                              dim={lit() !== null && !lit()?.has(node.key)}
                              onOpen={props.onOpen}
                              onPoint={setPointed}
                            />
                          </Guard>
                        </li>
                      )}
                    </For>
                  </ul>
                </Show>
                <Show when={map().more[column.id] > 0}>
                  <p class="mt-2 text-xs text-muted-foreground">
                    And {map().more[column.id].toLocaleString("en")} more, not drawn.
                  </p>
                </Show>
              </section>
            )}
          </For>
        </div>
      </div>
    </Show>
  );
}

/**
 * The map of a place's items. Inside its own boundary: data no guard expected says so here, and
 * the page's other tabs stay.
 */
export function PlaceMapView(props: {
  items: Item[];
  kinds: Kind[];
  onOpen: (item: Item) => void;
}) {
  return (
    <ErrorBoundary
      fallback={(_error, reset) => (
        <EmptyState
          icon={<Network class="h-5 w-5" />}
          title="Could not draw the map"
          description="Something this place reported could not be drawn. The Found list still shows every item."
          action={
            <Button variant="secondary" onClick={() => reset()}>
              Try again
            </Button>
          }
        />
      )}
    >
      <MapBody items={props.items} kinds={props.kinds} onOpen={props.onOpen} />
    </ErrorBoundary>
  );
}
