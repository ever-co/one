import ArrowDown from "lucide-solid/icons/arrow-down";
import ArrowUp from "lucide-solid/icons/arrow-up";
import ArrowUpDown from "lucide-solid/icons/arrow-up-down";
import Ellipsis from "lucide-solid/icons/ellipsis";
import Rows3 from "lucide-solid/icons/rows-3";
import X from "lucide-solid/icons/x";
import {
  type Accessor,
  createMemo,
  createSignal,
  createUniqueId,
  For,
  type JSX,
  onCleanup,
  Show,
} from "solid-js";
import { buttonVariants } from "./button";
import { cn } from "./cn";
import { Table, THead, Tr } from "./layout";
import { DropdownMenu, type MenuItem } from "./overlays";
import { NativeSelect } from "./primitives";

// ── Sorting ─────────────────────────────────────────────────────────────────

export type SortDir = "asc" | "desc";

/** Which column a table is sorted by. `null` is the order the rows came in. */
export interface SortState {
  column: string;
  dir: SortDir;
}

/** A value a column sorts by. Empty values (`null`, `undefined`, `""`) go last either way. */
export type SortValue = string | number | null | undefined;

/** Reads a sort from the address (`?sort=started:desc`). */
export function parseSort(value: string | null | undefined): SortState | null {
  if (!value) return null;
  const [column, dir] = value.split(":");
  if (!column) return null;
  return { column, dir: dir === "desc" ? "desc" : "asc" };
}

/** Writes a sort for the address; `undefined` removes the parameter. */
export function sortParam(sort: SortState | null): string | undefined {
  return sort ? `${sort.column}:${sort.dir}` : undefined;
}

/**
 * The sort after a click on a column's header: its first direction, then the other, then the
 * order the rows came in. A date column starts with the newest (`first: "desc"`).
 */
export function nextSort(
  current: SortState | null,
  column: string,
  first: SortDir = "asc",
): SortState | null {
  if (current?.column !== column) return { column, dir: first };
  if (current.dir === first) return { column, dir: first === "asc" ? "desc" : "asc" };
  return null;
}

/** Sorts rows by a value; stable, numbers as numbers, text with numbers in it naturally. */
export function sortRows<T>(rows: T[], by: ((row: T) => SortValue) | undefined, dir: SortDir): T[] {
  if (!by) return rows;
  const factor = dir === "desc" ? -1 : 1;
  const empty = (v: SortValue) => v === null || v === undefined || v === "";
  return rows
    .map((row, index) => ({ row, index, value: by(row) }))
    .sort((a, b) => {
      if (empty(a.value) || empty(b.value)) {
        if (empty(a.value) && empty(b.value)) return a.index - b.index;
        return empty(a.value) ? 1 : -1;
      }
      const order =
        typeof a.value === "number" && typeof b.value === "number"
          ? a.value - b.value
          : String(a.value).localeCompare(String(b.value), undefined, {
              numeric: true,
              sensitivity: "base",
            });
      return order === 0 ? a.index - b.index : order * factor;
    })
    .map((entry) => entry.row);
}

// ── Density and narrow screens ──────────────────────────────────────────────

export type Density = "comfortable" | "compact";

// One choice for every table, for the visit (spec 046: preferences are not stored without a store).
const [current, setDensity] = createSignal<Density>("comfortable");

/** The row density every `DataTable` uses now. */
export function density(): Density {
  return current();
}

/** A toggle for compact rows; every `DataTable` follows it. */
export function DensityToggle(props: { class?: string }) {
  return (
    <button
      type="button"
      aria-pressed={density() === "compact"}
      class={cn(
        buttonVariants({ variant: "ghost", size: "sm" }),
        density() === "compact" && "bg-surface-secondary text-foreground",
        props.class,
      )}
      onClick={() => setDensity(density() === "compact" ? "comfortable" : "compact")}
    >
      <Rows3 class="h-4 w-4" />
      Compact rows
    </button>
  );
}

/**
 * Whether a media query matches, live. Where there is no `matchMedia` (server rendering, some
 * test environments) it answers `fallback`.
 */
export function createMediaQuery(query: string, fallback = true): Accessor<boolean> {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
    return () => fallback;
  }
  const media = window.matchMedia(query);
  const [matches, setMatches] = createSignal(media.matches);
  const onChange = (event: MediaQueryListEvent) => setMatches(event.matches);
  media.addEventListener?.("change", onChange);
  onCleanup(() => media.removeEventListener?.("change", onChange));
  return matches;
}

// ── Filter chips ────────────────────────────────────────────────────────────

/** An active filter, as it reads: "Status: Running". */
export interface FilterChip {
  id: string;
  label: string;
}

/**
 * The filters a list is narrowed by, each removable. The page keeps them in the address, so a
 * filtered list is a link that can be shared; the chips only show and remove them.
 */
export function FilterChips(props: {
  chips: FilterChip[];
  onRemove: (id: string) => void;
  onClear?: () => void;
  class?: string;
}) {
  return (
    <Show when={props.chips.length > 0}>
      <ul
        aria-label="Active filters"
        class={cn("flex flex-wrap items-center gap-1.5", props.class)}
      >
        <For each={props.chips}>
          {(chip) => (
            <li class="inline-flex items-center gap-1 rounded-full border border-border bg-surface-secondary/60 py-0.5 pr-1 pl-2.5 text-xs">
              {chip.label}
              <button
                type="button"
                class="rounded-full p-0.5 text-muted-foreground hover:bg-surface-secondary hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none"
                aria-label={`Remove the filter ${chip.label}`}
                onClick={() => props.onRemove(chip.id)}
              >
                <X class="h-3 w-3" />
              </button>
            </li>
          )}
        </For>
        <Show when={props.onClear && props.chips.length > 1}>
          <li>
            <button
              type="button"
              class="rounded px-1 text-xs font-medium text-primary hover:underline focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none"
              onClick={() => props.onClear?.()}
            >
              Clear all
            </button>
          </li>
        </Show>
      </ul>
    </Show>
  );
}

// ── The table ───────────────────────────────────────────────────────────────

/** One column of a `DataTable`. */
export interface Column<T> {
  id: string;
  /** The header, and the label of the value on a phone's card. */
  header: string;
  cell: (row: T) => JSX.Element;
  /** What the column sorts by; a column without it does not sort. */
  sortBy?: (row: T) => SortValue;
  /** The first direction a click sorts in (default `asc`; `desc` for dates: newest first). */
  sortFirst?: SortDir;
  align?: "left" | "right";
  class?: string;
  /** The header is for screen readers only. */
  hideHeader?: boolean;
  /** On a phone: the card's heading, a labelled value (default), or left out. */
  card?: "title" | "field" | "none";
}

const SORT_WORDS: Record<SortDir, string> = { asc: "ascending", desc: "descending" };

/**
 * A list of records as a table (spec 046): headers that sort (the state is the `aria-sort` of the
 * header; mirror it in the address with `parseSort` / `sortParam`), a menu per row, compact rows
 * (`DensityToggle`), and under 640 px a card per row with the same values. A list loaded in pages
 * passes `partial`: the sort then says it covers the loaded rows.
 */
export function DataTable<T>(props: {
  rows: T[];
  columns: Column<T>[];
  /** What the rows are, for screen readers: "Operations, newest first". */
  caption: string;
  /** Controlled sort; without `onSortChange` the table keeps its own. */
  sort?: SortState | null;
  onSortChange?: (sort: SortState | null) => void;
  rowMenu?: (row: T) => MenuItem[];
  /** How a row is named in its menu's label: "Actions for web". */
  rowName?: (row: T) => string;
  /** A click on a row (keep a link in its first cell for the keyboard). */
  onRowClick?: (row: T) => void;
  /**
   * A row's lasting identity. With it a re-read updates rows in place (an open menu stays open, a
   * focused control keeps focus); without it a row is its object.
   */
  rowKey?: (row: T) => string;
  /** More rows exist than are loaded. */
  partial?: boolean;
  class?: string;
}) {
  const [own, setOwn] = createSignal<SortState | null>(null);
  const sort = () => (props.onSortChange ? (props.sort ?? null) : own());
  const change = (next: SortState | null) =>
    props.onSortChange ? props.onSortChange(next) : setOwn(next);
  const wide = createMediaQuery("(min-width: 640px)");
  const sortId = createUniqueId();
  // A click on a row opens it, unless it started on a control inside the row (a link, the menu's
  // button) or outside the row's own elements: Solid passes events from portalled content (the
  // menu's items) to the component that opened it.
  const rowClick = (row: Accessor<T>) =>
    props.onRowClick
      ? (event: MouseEvent) => {
          const target = event.target as Element | null;
          const own = event.currentTarget as Element | null;
          if (!target || !own?.contains?.(target)) return;
          if (target.closest?.("a, button, input, select, textarea, label")) return;
          props.onRowClick?.(row());
        }
      : undefined;
  const compact = () => density() === "compact";

  const sortable = () => props.columns.filter((c) => c.sortBy);
  const sorted = createMemo(() => {
    const s = sort();
    const column = s ? props.columns.find((c) => c.id === s.column) : undefined;
    return column && s ? sortRows(props.rows, column.sortBy, s.dir) : props.rows;
  });
  const titleColumns = () => {
    const titled = props.columns.filter((c) => c.card === "title");
    return titled.length > 0 ? titled : props.columns.slice(0, 1);
  };
  const fieldColumns = () => {
    const titles = new Set(titleColumns().map((c) => c.id));
    return props.columns.filter((c) => !titles.has(c.id) && c.card !== "none");
  };

  // Rows by key, when the page gives one: the list of keys keeps each row's elements.
  const byKey = createMemo(() => {
    const key = props.rowKey;
    return key ? new Map(sorted().map((row) => [key(row), row])) : null;
  });
  const keys = createMemo(() => [...(byKey()?.keys() ?? [])]);
  const eachRow = (render: (row: Accessor<T>) => JSX.Element) => (
    <Show when={props.rowKey} fallback={<For each={sorted()}>{(row) => render(() => row)}</For>}>
      <For each={keys()}>
        {(key) => <Show when={byKey()?.get(key)}>{(row) => render(row)}</Show>}
      </For>
    </Show>
  );

  const menu = (row: Accessor<T>) => (
    <Show when={props.rowMenu?.(row())}>
      {(items) => (
        <Show when={items().length > 0}>
          <DropdownMenu
            label={`Actions for ${props.rowName?.(row()) ?? "this row"}`}
            triggerClass={buttonVariants({ variant: "ghost", size: "icon" })}
            trigger={<Ellipsis class="h-4 w-4" />}
            items={items()}
          />
        </Show>
      )}
    </Show>
  );

  const sortNote = () => (
    <Show when={props.partial && sort()}>
      <p class="mt-2 text-xs text-muted-foreground">
        Sorted within the {props.rows.length} loaded. Load more to include the rest.
      </p>
    </Show>
  );

  return (
    <div class={props.class}>
      <Show
        when={wide()}
        fallback={
          <>
            <Show when={sortable().length > 0}>
              <div class="mb-2 flex items-center justify-end gap-2">
                <label for={sortId} class="text-xs text-muted-foreground">
                  Sort by
                </label>
                <NativeSelect
                  id={sortId}
                  class="h-8 w-auto text-xs"
                  value={sortParam(sort()) ?? ""}
                  onChange={(e) => change(parseSort(e.currentTarget.value))}
                >
                  <option value="">The default order</option>
                  <For each={sortable()}>
                    {(c) => (
                      <>
                        <option value={`${c.id}:asc`}>
                          {c.header}, {SORT_WORDS.asc}
                        </option>
                        <option value={`${c.id}:desc`}>
                          {c.header}, {SORT_WORDS.desc}
                        </option>
                      </>
                    )}
                  </For>
                </NativeSelect>
              </div>
            </Show>
            <ul class="space-y-2" aria-label={props.caption}>
              {eachRow((row) => (
                // biome-ignore lint/a11y/useKeyWithClickEvents: the card's title link opens it from the keyboard
                <li
                  class={cn(
                    "rounded-lg border border-border/60 bg-surface text-xs",
                    compact() ? "p-2" : "p-3",
                    props.onRowClick && "cursor-pointer hover:bg-surface-secondary/40",
                  )}
                  onClick={rowClick(row)}
                >
                  <div class="flex items-start justify-between gap-2">
                    <div class="min-w-0 space-y-0.5 text-sm">
                      <For each={titleColumns()}>{(c) => <div>{c.cell(row())}</div>}</For>
                    </div>
                    {menu(row)}
                  </div>
                  <Show when={fieldColumns().length > 0}>
                    <dl class="mt-2 grid grid-cols-[minmax(5rem,auto)_1fr] gap-x-3 gap-y-1">
                      <For each={fieldColumns()}>
                        {(c) => (
                          <>
                            <dt class="text-muted-foreground">{c.header}</dt>
                            <dd class="min-w-0 break-words">{c.cell(row())}</dd>
                          </>
                        )}
                      </For>
                    </dl>
                  </Show>
                </li>
              ))}
            </ul>
            {sortNote()}
          </>
        }
      >
        <Table>
          <caption class="sr-only">{props.caption}</caption>
          <THead>
            <tr>
              <For each={props.columns}>
                {(c) => {
                  const active = () => sort()?.column === c.id;
                  return (
                    <th
                      scope="col"
                      aria-sort={
                        c.sortBy
                          ? active()
                            ? sort()?.dir === "desc"
                              ? "descending"
                              : "ascending"
                            : "none"
                          : undefined
                      }
                      class={cn(
                        "px-3 font-medium",
                        compact() ? "py-1.5" : "py-2",
                        c.align === "right" ? "text-right" : "text-left",
                      )}
                    >
                      <Show
                        when={c.sortBy}
                        fallback={<span class={cn(c.hideHeader && "sr-only")}>{c.header}</span>}
                      >
                        <button
                          type="button"
                          class={cn(
                            "-mx-1 inline-flex items-center gap-1 rounded px-1 uppercase tracking-wide hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none",
                            active() && "text-foreground",
                          )}
                          onClick={() => change(nextSort(sort(), c.id, c.sortFirst))}
                        >
                          {c.header}
                          <Show
                            when={active()}
                            fallback={<ArrowUpDown class="h-3 w-3 opacity-50" />}
                          >
                            <Show
                              when={sort()?.dir === "desc"}
                              fallback={<ArrowUp class="h-3 w-3" />}
                            >
                              <ArrowDown class="h-3 w-3" />
                            </Show>
                          </Show>
                        </button>
                      </Show>
                    </th>
                  );
                }}
              </For>
              <Show when={props.rowMenu}>
                <th scope="col" class="w-10 px-3">
                  <span class="sr-only">Actions</span>
                </th>
              </Show>
            </tr>
          </THead>
          <tbody>
            {eachRow((row) => (
              <Tr onClick={rowClick(row)}>
                <For each={props.columns}>
                  {(c) => (
                    <td
                      class={cn(
                        "px-3",
                        compact() ? "py-1" : "py-2",
                        c.align === "right" && "text-right",
                        c.class,
                      )}
                    >
                      {c.cell(row())}
                    </td>
                  )}
                </For>
                <Show when={props.rowMenu}>
                  <td class={cn("px-3 text-right", compact() ? "py-0.5" : "py-1")}>{menu(row)}</td>
                </Show>
              </Tr>
            ))}
          </tbody>
        </Table>
        {sortNote()}
      </Show>
    </div>
  );
}
