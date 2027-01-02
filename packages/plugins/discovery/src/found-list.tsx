/**
 * What a scan found on one place, in groups by what each thing is for (spec 080 decision 28):
 * Apps, Databases and caches, Sites, Schedules, Open ports, Everything else, and apart from them
 * what Ever One made itself. Each group folds; each row has the state, the name and what it is,
 * the kind's two summary facts and the notes, and a box to tick it for adoption.
 */
import type { FoundPlace } from "@ever-one/plugin-sdk";
import { Badge, type Column, DataTable, StatusChip } from "@ever-one/ui";
import ChevronDown from "lucide-solid/icons/chevron-down";
import ChevronRight from "lucide-solid/icons/chevron-right";
import {
  createEffect,
  createMemo,
  createRoot,
  createSignal,
  createUniqueId,
  For,
  getOwner,
  type JSX,
  onCleanup,
  Show,
} from "solid-js";
import {
  type Adoption,
  adoptable,
  type GroupId,
  grouped,
  hasState,
  type Item,
  type Kind,
  nameOf,
  neverAdopted,
  notesList,
  ownerGuessed,
  SNAPSHOT_BILLING,
  stateView,
  summaryFacts,
  text,
  whatItIs,
} from "./model";
import { byWeight } from "./notes";
import { Guard, ItemState, NoteChip, Words } from "./parts";
import { ItemActions } from "./regions";

/** One group, folded or open, with its count. */
function Group(props: {
  id: GroupId;
  title: string;
  count: number;
  children: JSX.Element;
  /** Folded at first (what One made is listed folded: there is nothing to do with it). */
  folded?: boolean;
}) {
  const [open, setOpen] = createSignal(!props.folded);
  const region = createUniqueId();
  return (
    <section class="mb-5" data-group={props.id}>
      <h2 class="mb-2 text-sm font-semibold">
        <button
          type="button"
          class="-mx-1 inline-flex items-center gap-1.5 rounded px-1 py-0.5 hover:bg-surface-secondary focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none"
          aria-expanded={open()}
          aria-controls={region}
          onClick={() => setOpen(!open())}
        >
          <Show when={open()} fallback={<ChevronRight class="h-4 w-4" aria-hidden="true" />}>
            <ChevronDown class="h-4 w-4" aria-hidden="true" />
          </Show>
          {props.title}
          <span class="rounded-full bg-surface-secondary px-1.5 text-xs font-medium text-muted-foreground tabular-nums">
            {props.count}
          </span>
        </button>
      </h2>
      <div id={region} hidden={!open()}>
        {props.children}
      </div>
    </section>
  );
}

export function FoundList(props: {
  /** The place the list is of, for other plugins' actions on its items. */
  place: FoundPlace;
  items: Item[];
  kinds: Kind[];
  adoptions: Adoption[];
  selected: Set<string>;
  onToggle: (id: string, on: boolean) => void;
  canAdopt: boolean;
  /** Why the boxes cannot be ticked, when they cannot. */
  adoptReason: string;
  onOpen: (item: Item) => void;
}) {
  /** "Adopted as edge proxy", "Adopted with shop" (it came with its stack), or just "Adopted". */
  const adoptedWords = (item: Item) => {
    const name = item.adoption
      ? text(props.adoptions.find((a) => a.id === item.adoption?.id)?.name)
      : "";
    if (!name) return "Adopted";
    return item.adoption?.via === "includes" ? `Adopted with ${name}` : `Adopted as ${name}`;
  };

  // Other plugins' actions, drawn once per item. A re-read of the list draws each row's cells
  // again; drawn with them, an action would be drawn anew and drop what it holds open (an adopt
  // sheet and the command it shows once). Each follows its item by id, and goes when the item
  // leaves the list or the list goes.
  const owner = getOwner();
  const byId = createMemo(() => new Map(props.items.map((i) => [text(i.id), i])));
  const drawn = new Map<string, { node: JSX.Element; dispose: () => void }>();
  const actionsOf = (item: Item) => {
    const id = text(item.id);
    // An item without an id (a hostile place's) cannot be followed: drawn with its row.
    if (!id) return <ItemActions item={item} place={props.place} />;
    let kept = drawn.get(id);
    if (!kept) {
      // The item as the list has it now; as last read for the moment it leaves the list, until
      // its drawing goes (the effect below).
      let last = item;
      const current = () => {
        last = byId().get(id) ?? last;
        return last;
      };
      kept = createRoot(
        (dispose) => ({ node: <ItemActions item={current()} place={props.place} />, dispose }),
        owner,
      );
      drawn.set(id, kept);
    }
    return kept.node;
  };
  // An item's drawing goes when it leaves the list (what it held open with it).
  createEffect(() => {
    const present = byId();
    for (const [id, kept] of drawn) {
      if (!present.has(id)) {
        kept.dispose();
        drawn.delete(id);
      }
    }
  });
  onCleanup(() => {
    for (const kept of drawn.values()) kept.dispose();
    drawn.clear();
  });

  // Every cell draws inside a guard: an item of a shape nobody expected shows as "could not be
  // shown" with its key, and every other row stays.
  const columns: Column<Item>[] = [
    {
      id: "name",
      header: "Name",
      card: "title",
      class: "w-[28%]",
      sortBy: (i) => nameOf(i),
      cell: (item) => (
        <Guard itemKey={item.key}>
          <div class="flex min-w-0 items-start gap-2.5">
            <Show
              when={adoptable(item, props.kinds)}
              fallback={<span class="inline-block w-4 shrink-0" aria-hidden="true" />}
            >
              <input
                type="checkbox"
                class="mt-0.5 h-4 w-4 shrink-0 accent-primary disabled:cursor-not-allowed"
                aria-label={`Select ${nameOf(item)} to adopt`}
                title={props.canAdopt ? undefined : props.adoptReason}
                disabled={!props.canAdopt}
                checked={props.selected.has(item.id)}
                onChange={(e) => props.onToggle(item.id, e.currentTarget.checked)}
              />
            </Show>
            <div class="min-w-0">
              <button
                type="button"
                data-row-opener
                class="text-left font-medium break-all hover:text-primary hover:underline focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none"
                onClick={() => props.onOpen(item)}
              >
                <Words value={nameOf(item)} />
              </button>
              <p class="text-muted-foreground">
                <Words value={whatItIs(item, props.kinds)} />
              </p>
              <Show when={neverAdopted(item)}>
                {(why) => (
                  <p class="text-xs text-muted-foreground" data-never-adopted>
                    Never adopted: <Words value={why()} />
                  </p>
                )}
              </Show>
              <Show when={item.adopted === true || ownerGuessed(item)}>
                <div class="mt-1 flex flex-wrap gap-1">
                  <Show when={item.adopted === true}>
                    <Badge tone="primary">
                      <Words value={adoptedWords(item)} />
                    </Badge>
                  </Show>
                  <Show when={ownerGuessed(item)}>
                    <Badge>guess: owner not visible</Badge>
                  </Show>
                </div>
              </Show>
              {actionsOf(item)}
            </div>
          </div>
        </Guard>
      ),
    },
    {
      id: "state",
      header: "State",
      // The same widths in every group, so the columns line up from one group to the next.
      class: "w-[8rem] whitespace-nowrap",
      sortBy: (i) => (hasState(i) ? stateView(i).label : null),
      cell: (item) => (
        <Guard itemKey={item.key} quiet>
          <ItemState item={item} />
        </Guard>
      ),
    },
    {
      id: "facts",
      header: "Details",
      class: "w-[30%] max-w-[24rem]",
      cell: (item) => (
        <Guard itemKey={item.key} quiet>
          <dl class="grid grid-cols-[auto_minmax(0,1fr)] gap-x-2 gap-y-0.5">
            <For each={summaryFacts(item, props.kinds)}>
              {([label, value]) => (
                <>
                  <dt class="text-muted-foreground">{label}</dt>
                  <dd class="min-w-0 truncate font-mono" title={value}>
                    <Words value={value} />
                  </dd>
                </>
              )}
            </For>
          </dl>
        </Guard>
      ),
    },
    {
      id: "notes",
      header: "Notes",
      cell: (item) => (
        <Guard itemKey={item.key} quiet>
          <Show
            when={notesList(item).length > 0}
            fallback={<span class="text-muted-foreground">—</span>}
          >
            <ul class="flex flex-wrap gap-1" aria-label={`Notes on ${nameOf(item)}`}>
              <For each={byWeight(notesList(item))}>
                {(note) => (
                  <li>
                    <NoteChip note={note} kind={text(item.kind)} place={text(item.source_kind)} />
                  </li>
                )}
              </For>
            </ul>
          </Show>
        </Guard>
      ),
    },
  ];

  // Groups by id, so a re-read of the list keeps each group (and whether it is folded).
  const groups = createMemo(() => grouped(props.items));
  const ids = createMemo(() => groups().map((g) => g.id));

  return (
    <For each={ids()}>
      {(id) => {
        const group = () => groups().find((g) => g.id === id);
        return (
          <Show when={group()}>
            {(g) => (
              <Group id={id} title={g().title} count={g().items.length} folded={id === "managed"}>
                <Show when={id === "managed"}>
                  <p class="mb-2 text-xs text-muted-foreground">
                    Ever One made these: they are managed already, so there is nothing to adopt.
                  </p>
                </Show>
                <Show
                  when={
                    id === "account-data" &&
                    g().items.some((item) => item.kind === "cloud.snapshot")
                  }
                >
                  <p class="mb-2 text-xs text-muted-foreground">{SNAPSHOT_BILLING}</p>
                </Show>
                <DataTable
                  rows={g().items}
                  columns={columns}
                  caption={`${g().title}: ${g().items.length}`}
                  rowKey={(i) => text(i.id)}
                  onRowClick={props.onOpen}
                />
              </Group>
            )}
          </Show>
        );
      }}
    </For>
  );
}

/** A place's online state as a chip. */
export function OnlineChip(props: { online: boolean | null }) {
  return (
    <Show
      when={props.online !== null}
      fallback={<StatusChip tone="neutral" label="Not listed" icon="dashed" />}
    >
      <Show
        when={props.online}
        fallback={<StatusChip tone="warning" label="Offline" icon="warning" />}
      >
        <StatusChip tone="success" label="Online" icon="check" />
      </Show>
    </Show>
  );
}
