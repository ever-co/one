import { type CommandItem, type FrontendPlugin, navFor } from "@ever-one/plugin-sdk";
import { cn } from "@ever-one/ui";
import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
import { Portal } from "solid-js/web";
import { createServerSearch } from "./palette-search";

interface Entry {
  label: string;
  hint?: string;
  /** The page it opens, when it opens one: what "Recent" remembers. */
  href?: string;
  run: () => void;
}

/** The pages last opened from the palette, newest first, for the visit (no preference store yet). */
const RECENT_MAX = 5;
const [recent, setRecent] = createSignal<{ label: string; hint?: string; href: string }[]>([]);

interface Group {
  heading?: string;
  entries: Entry[];
}

/**
 * Ctrl/Cmd+K: every navigation item plus each plugin's commands, filtered as you type, and below
 * them results from the server (`commandSearch`, the search plugin) once the query is long enough.
 * Without that plugin, or offline, it is the local list alone.
 */
export function CommandPalette(props: {
  open: boolean;
  onClose: () => void;
  plugins: FrontendPlugin[];
  navigate: (href: string) => void;
  projectId: string | null;
  /** Commands the shell adds itself (privacy choices). */
  extra?: CommandItem[];
}) {
  const [query, setQuery] = createSignal("");
  const [index, setIndex] = createSignal(0);
  let input: HTMLInputElement | undefined;

  const toEntry = (item: CommandItem): Entry => ({
    label: item.label,
    hint: item.hint,
    href: item.href,
    run: () => {
      if (item.href) props.navigate(item.href);
      else item.run?.();
    },
  });

  const entries = createMemo<Entry[]>(() => {
    const nav = (["workspace", "team", "account"] as const).flatMap((g) =>
      navFor(props.plugins, g),
    );
    const project = props.projectId ? navFor(props.plugins, "project") : [];
    const fromNav = [...nav, ...project].map((item) => {
      const href = props.projectId ? item.href.replace(":projectId", props.projectId) : item.href;
      return {
        label: item.label,
        // A project page says which project, so a recent one from another project reads right.
        hint: item.group === "project" ? (props.projectId ?? "Project") : "Go to",
        href,
        run: () => props.navigate(href),
      };
    });
    const commands = [
      ...props.plugins.flatMap((p) => p.commands?.() ?? []),
      ...(props.extra ?? []),
    ];
    return [...fromNav, ...commands.map(toEntry)];
  });

  const filtered = createMemo(() => {
    const q = query().trim().toLowerCase();
    return q ? entries().filter((e) => e.label.toLowerCase().includes(q)) : entries();
  });

  const providers = createMemo(() =>
    props.plugins.flatMap((p) => (p.commandSearch ? [p.commandSearch] : [])),
  );
  const server = createServerSearch(query, providers, () => ({ projectId: props.projectId }));

  // With nothing typed, the pages last opened from here come first.
  const recents = createMemo<Entry[]>(() =>
    query().trim() ? [] : recent().map((r) => ({ ...r, run: () => props.navigate(r.href) })),
  );

  const groups = createMemo<Group[]>(() => [
    { heading: "Recent", entries: recents() },
    { heading: recents().length > 0 ? "Everything" : undefined, entries: filtered() },
    ...server.results().map((r) => ({ heading: r.group, entries: r.items.map(toEntry) })),
  ]);
  /** Every entry in display order, for the arrow keys and Enter. */
  const flat = createMemo(() => groups().flatMap((g) => g.entries));
  const offsets = createMemo(() => {
    let at = 0;
    return groups().map((g) => {
      const start = at;
      at += g.entries.length;
      return start;
    });
  });

  // Opening moves focus to the input; closing returns it to what had it (the header's search
  // button, or wherever Ctrl/Cmd+K was pressed), as the kit's dialogs do, so a keyboard user
  // carries on from there rather than from the top of the page.
  let opener: HTMLElement | null = null;
  createEffect(() => {
    if (props.open) {
      const active = document.activeElement;
      opener = active instanceof HTMLElement && active !== document.body ? active : null;
      setQuery("");
      setIndex(0);
      queueMicrotask(() => input?.focus());
    } else if (opener) {
      const target = opener;
      opener = null;
      if (target.isConnected) target.focus({ preventScroll: true });
    }
  });

  // Results arriving (or going) can shrink the list under the highlight.
  createEffect(() => {
    const last = flat().length - 1;
    if (index() > last) setIndex(Math.max(last, 0));
  });

  const choose = (entry: Entry | undefined) => {
    if (!entry) return;
    const href = entry.href;
    if (href) {
      setRecent((list) =>
        [
          { label: entry.label, hint: entry.hint, href },
          ...list.filter((r) => r.href !== href),
        ].slice(0, RECENT_MAX),
      );
    }
    props.onClose();
    entry.run();
  };

  return (
    <Show when={props.open}>
      <Portal>
        <div class="fixed inset-0 z-50 flex items-start justify-center bg-black/50 p-4 pt-[15vh] dark:bg-black/70">
          <button
            type="button"
            class="absolute inset-0 cursor-default"
            aria-label="Close"
            onClick={props.onClose}
          />
          <div
            role="dialog"
            aria-label="Command palette"
            class="relative w-full max-w-lg overflow-hidden rounded-lg border border-border bg-popover text-popover-foreground shadow-xl"
            onKeyDown={(e) => {
              // Escape closes it from anywhere inside: the input, or a result Tab reached.
              if (e.key === "Escape") {
                e.preventDefault();
                props.onClose();
              }
            }}
          >
            <input
              ref={input}
              value={query()}
              onInput={(e) => {
                setQuery(e.currentTarget.value);
                setIndex(0);
              }}
              onKeyDown={(e) => {
                if (e.key === "ArrowDown") {
                  e.preventDefault();
                  setIndex((i) => Math.min(i + 1, flat().length - 1));
                }
                if (e.key === "ArrowUp") {
                  e.preventDefault();
                  setIndex((i) => Math.max(i - 1, 0));
                }
                if (e.key === "Enter") choose(flat()[index()]);
              }}
              placeholder="Type a command or search…"
              class="h-12 w-full border-b border-border bg-transparent px-4 text-sm outline-none"
              aria-label="Command"
            />
            <ul class="max-h-80 overflow-y-auto p-1">
              <Show
                when={flat().length > 0}
                fallback={
                  <li class="px-3 py-6 text-center text-sm text-muted-foreground">
                    {server.pending() ? "Searching…" : "No results"}
                  </li>
                }
              >
                <For each={groups()}>
                  {(group, g) => (
                    <>
                      <Show when={group.heading && group.entries.length > 0}>
                        <li
                          role="presentation"
                          class="px-3 pt-3 pb-1 text-[11px] font-medium uppercase tracking-wide text-subtle-foreground"
                        >
                          {group.heading}
                        </li>
                      </Show>
                      <For each={group.entries}>
                        {(entry, i) => {
                          const at = () => (offsets()[g()] ?? 0) + i();
                          return (
                            <li>
                              <button
                                type="button"
                                class={cn(
                                  "flex w-full items-center justify-between gap-3 rounded-sm px-3 py-2 text-left text-sm",
                                  at() === index()
                                    ? "bg-surface-secondary"
                                    : "hover:bg-surface-secondary",
                                )}
                                onMouseEnter={() => setIndex(at())}
                                onClick={() => choose(entry)}
                              >
                                <span class="min-w-0 truncate">{entry.label}</span>
                                <Show when={entry.hint}>
                                  <span class="shrink-0 text-xs text-subtle-foreground">
                                    {entry.hint}
                                  </span>
                                </Show>
                              </button>
                            </li>
                          );
                        }}
                      </For>
                    </>
                  )}
                </For>
              </Show>
            </ul>
          </div>
        </div>
      </Portal>
    </Show>
  );
}
