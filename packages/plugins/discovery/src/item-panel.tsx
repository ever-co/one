/**
 * One found thing in a side panel: every fact in a readable form, its links to the other things
 * of its place (a site → the service it sends traffic to → the database that service runs), its
 * notes with what they mean, its adoption and its history. The body draws inside a guard: an item
 * of a shape nobody expected says so, with its key, and the page around it stays.
 */
import { type FoundPlace, useLiveQuery } from "@ever-one/plugin-sdk";
import { Badge, Button, Copyable, formatDateTime, Loaded, Sheet, StatusChip } from "@ever-one/ui";
import { createMemo, For, type JSX, Show } from "solid-js";
import { discovery } from "./api";
import {
  type Adoption,
  adoptable,
  eventWords,
  factRows,
  type Item,
  type ItemEvent,
  type Kind,
  kindTitle,
  linksOf,
  list,
  nameOf,
  neverAdopted,
  notesList,
  ownerGuessed,
  relWords,
  roleOf,
  roleWords,
  SNAPSHOT_BILLING,
  text,
  whatItIs,
} from "./model";
import { byWeight, noteLabel } from "./notes";
import { FactValue, Guard, ItemState, NoteLine, Words } from "./parts";
import { ItemActions } from "./regions";

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <>
      <dt class="text-muted-foreground">{props.label}</dt>
      <dd class="min-w-0 break-words">{props.children}</dd>
    </>
  );
}

function Part(props: { title: string; children: JSX.Element }) {
  return (
    <section class="mt-6 first:mt-0">
      <h3 class="mb-2 text-sm font-semibold">{props.title}</h3>
      {props.children}
    </section>
  );
}

/** A timestamp the API gave, or a dash for anything else. */
const when = (at: unknown) => formatDateTime(typeof at === "string" ? at : null);

/** `fn()`, or `fallback` when it throws: for what the sheet draws outside the guard. */
function attempt<T>(fn: () => T, fallback: T): T {
  try {
    return fn();
  } catch {
    return fallback;
  }
}

interface PanelProps {
  item: Item;
  /** The place the item is of, for other plugins' actions on it. */
  place: FoundPlace;
  /** Every item of the place, to follow links. */
  items: Item[];
  kinds: Kind[];
  adoptions: Adoption[];
  topics: () => string[];
  canAdopt: boolean;
  /** Why adopting is not possible for this person, when it is not. */
  adoptReason: string;
  onOpen: (item: Item) => void;
  onAdopt: (item: Item) => void;
  onClose: () => void;
}

/** What the panel shows of the item, inside the guard. */
function PanelBody(props: PanelProps) {
  // By id: a re-read of the list hands a fresh object for the same item, which is not a new query.
  const id = createMemo(() => text(props.item.id));
  const [detail, { refetch }] = useLiveQuery(() => discovery.item(id()), props.topics);
  const links = createMemo(() => linksOf(props.item, props.items));
  const notes = () => notesList(props.item);
  const adoption = () =>
    props.item.adoption ? props.adoptions.find((a) => a.id === props.item.adoption?.id) : undefined;
  const kind = () => props.kinds.find((k) => k.id === props.item.kind);
  const facts = createMemo(() => factRows(props.item));

  return (
    <>
      {/* What other plugins offer on the item, as on its row (adopting a server). */}
      <ItemActions item={props.item} place={props.place} class="mb-4" />
      <dl class="grid grid-cols-[minmax(7rem,auto)_1fr] gap-x-4 gap-y-2 text-sm">
        <Row label="State">
          <ItemState item={props.item} />
        </Row>
        <Show when={roleOf(props.item)}>
          {(role) => (
            <Row label="What it is for">
              <Words value={roleWords(role())} />
              <Show when={typeof role().confidence === "number" && (role().confidence ?? 100) < 60}>
                <span class="ml-2 text-xs text-muted-foreground">(a guess from its name)</span>
              </Show>
            </Row>
          )}
        </Show>
        <Show when={props.item.managed === true}>
          <Row label="Managed">Ever One made it: there is nothing to adopt.</Row>
        </Show>
        <Show when={props.item.adoption}>
          {(a) => (
            <Row label="Adopted">
              <Show
                when={a().via === "includes"}
                fallback={
                  <>
                    as <Words value={adoption()?.name ?? "one of this team's"} />
                  </>
                }
              >
                with <Words value={adoption()?.name ?? "what it is part of"} />
              </Show>
            </Row>
          )}
        </Show>
        <Row label="First seen">{when(props.item.first_seen)}</Row>
        <Row label="Last seen">{when(props.item.last_seen)}</Row>
        <Show when={props.item.gone_at}>{(at) => <Row label="Gone since">{when(at())}</Row>}</Show>
        <Row label="Key">
          <Copyable value={text(props.item.key)} label="Copy the item's key" />
        </Row>
      </dl>

      <Show when={notes().length > 0}>
        <Part title="Read first">
          <ul class="space-y-2">
            <For each={byWeight(notes())}>
              {(note) => (
                <NoteLine
                  note={note}
                  kind={text(props.item.kind)}
                  place={text(props.item.source_kind)}
                />
              )}
            </For>
          </ul>
        </Part>
      </Show>

      <Show when={links().length > 0}>
        <Part title="Connected to">
          <ul class="flex flex-wrap gap-2" aria-label="Connected things">
            <For each={links()}>
              {(link) => (
                <li>
                  <Show
                    when={link.target}
                    fallback={
                      <span class="inline-flex items-center gap-1 rounded-full border border-dashed border-border px-2.5 py-1 text-xs text-muted-foreground">
                        {relWords(link.rel, link.direction)}
                        <span class="font-mono">
                          <Words value={link.key} />
                        </span>
                      </span>
                    }
                  >
                    {(target) => (
                      <button
                        type="button"
                        class="inline-flex items-center gap-1 rounded-full border border-border bg-surface-secondary/60 px-2.5 py-1 text-xs hover:border-primary/40 hover:bg-surface-secondary focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none"
                        onClick={() => props.onOpen(target())}
                      >
                        <span class="text-muted-foreground">
                          {relWords(link.rel, link.direction)}
                        </span>
                        <span class="font-medium">
                          <Words value={nameOf(target())} />
                        </span>
                        <span class="text-muted-foreground">
                          · <Words value={kindTitle(target().kind, props.kinds)} />
                        </span>
                      </button>
                    )}
                  </Show>
                </li>
              )}
            </For>
          </ul>
          <Show when={ownerGuessed(props.item)}>
            <p class="mt-2 text-xs text-muted-foreground">
              What holds this port is a guess: its process was not visible to the scan, and one
              service is known to use this port by default.
            </p>
          </Show>
        </Part>
      </Show>

      <Part title="Facts">
        <Show
          when={facts().length > 0}
          fallback={<p class="text-sm text-muted-foreground">The scan reported no facts.</p>}
        >
          <dl class="grid grid-cols-[minmax(7rem,auto)_minmax(0,1fr)] gap-x-4 gap-y-2 text-sm tabular-nums [overflow-wrap:anywhere]">
            <For each={facts()}>
              {(row) => (
                <Row label={row.label}>
                  <Guard itemKey={row.name} quiet>
                    <FactValue name={row.name} value={row.value} />
                  </Guard>
                </Row>
              )}
            </For>
          </dl>
        </Show>
        <Show when={props.item.kind === "cloud.snapshot" ? SNAPSHOT_BILLING : kind()?.description}>
          {(description) => <p class="mt-3 text-xs text-muted-foreground">{description()}</p>}
        </Show>
      </Part>

      <Part title="History">
        <Loaded resource={detail} subject="this item's history" onRetry={refetch}>
          {(d) => (
            <>
              <Show
                when={list(d().history).length > 0}
                fallback={<p class="text-sm text-muted-foreground">No events kept.</p>}
              >
                <ol class="space-y-1.5 text-sm">
                  <For each={list(d().history) as ItemEvent[]}>
                    {(event) => (
                      <li class="flex flex-wrap items-baseline gap-x-3">
                        <span class="whitespace-nowrap text-xs text-muted-foreground tabular-nums">
                          {when(event.at)}
                        </span>
                        <span>
                          <Words value={eventWords(event, noteLabel)} />
                        </span>
                      </li>
                    )}
                  </For>
                </ol>
              </Show>
              <Show when={list(d().adoptions).length > 0}>
                <h4 class="mt-4 mb-1.5 text-xs font-semibold text-muted-foreground uppercase tracking-wide">
                  Adoptions
                </h4>
                <ul class="space-y-1.5 text-sm">
                  <For each={list(d().adoptions) as Adoption[]}>
                    {(a) => (
                      <li class="flex flex-wrap items-center gap-2">
                        <span class="font-medium">
                          <Words value={a.name} />
                        </span>
                        <Show
                          when={a.active}
                          fallback={<Badge>released {when(a.released_at)}</Badge>}
                        >
                          <StatusChip tone="success" label="In force" />
                        </Show>
                        <span class="text-xs text-muted-foreground">
                          adopted {when(a.adopted_at)}
                        </span>
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </>
          )}
        </Loaded>
      </Part>
    </>
  );
}

export function ItemPanel(props: PanelProps) {
  const canBeAdopted = () => attempt(() => adoptable(props.item, props.kinds), false);
  const never = () => attempt(() => neverAdopted(props.item), "");
  return (
    <Sheet
      open
      onOpenChange={(open) => {
        if (!open) props.onClose();
      }}
      title={attempt(() => nameOf(props.item), "This item")}
      description={attempt(() => whatItIs(props.item, props.kinds), "")}
      footer={
        <>
          <Show when={canBeAdopted() && !props.canAdopt}>
            <p class="mr-auto self-center text-xs text-muted-foreground">{props.adoptReason}</p>
          </Show>
          <Show when={never()}>
            {(why) => (
              <p class="mr-auto self-center text-xs text-muted-foreground" data-never-adopted>
                Never adopted: <Words value={why()} />
              </p>
            )}
          </Show>
          <Button variant="ghost" onClick={() => props.onClose()}>
            Close
          </Button>
          <Show when={canBeAdopted()}>
            <Button disabled={!props.canAdopt} onClick={() => props.onAdopt(props.item)}>
              Adopt…
            </Button>
          </Show>
        </>
      }
    >
      <Guard itemKey={props.item.key}>
        <PanelBody {...props} />
      </Guard>
    </Sheet>
  );
}
