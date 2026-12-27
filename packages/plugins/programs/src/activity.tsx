import { A, api, me, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  ended,
  endedSince,
  kindLabel,
  type ProgramView,
  subjectHref,
  topicFor,
  waiting,
  words,
} from "@ever-one/programs";
import { StatusChip, statusView, toast } from "@ever-one/ui";
import Activity from "lucide-solid/icons/activity";
import {
  createEffect,
  createResource,
  createSignal,
  createUniqueId,
  For,
  on,
  onCleanup,
  onMount,
  Show,
} from "solid-js";

const topics = () => {
  const workspace = me()?.workspace?.id;
  return workspace ? [topicFor(workspace)] : [];
};

/** How many finished operations the panel lists. */
const FINISHED = 20;

function Row(props: { program: ProgramView; onOpen: () => void }) {
  const p = () => props.program;
  return (
    <li class="rounded-md px-2 py-2 hover:bg-surface-secondary">
      <div class="flex items-center justify-between gap-2">
        <A
          href={`/operations/${p().id}`}
          class="min-w-0 truncate text-sm font-medium hover:underline"
          onClick={() => props.onOpen()}
        >
          {kindLabel(p().kind)}
        </A>
        <StatusChip domain="program" state={p().status} />
      </div>
      <p class="mt-0.5 truncate text-xs text-muted-foreground">
        <Show
          when={p().subject && subjectHref(p().subject)}
          fallback={<span>{ended(p().status) ? "" : words(p().label)}</span>}
        >
          {(href) => (
            <A href={href()} class="font-mono hover:underline" onClick={() => props.onOpen()}>
              {p().subject}
            </A>
          )}
        </Show>
        <Show when={!ended(p().status)}>
          <Show when={waiting(p())} fallback={<> · {words(p().label)}</>}>
            {(why) => <> · {why()}</>}
          </Show>
        </Show>
      </p>
    </li>
  );
}

/**
 * The activity centre (spec 046 decision 22): a header button with the number of operations running
 * or waiting in the team, a panel with them and the last ones that finished, and a toast when an
 * operation the person started ends, whatever page they are on.
 */
export function ActivityCenter() {
  const panelId = createUniqueId();
  const [open, setOpen] = createSignal(false);
  const [active] = useLiveQuery(
    () => api.get<ProgramView[]>("/v1/programs?status=active&limit=50"),
    topics,
  );
  // The finished list is read when the panel opens, and again on every change while it is open.
  const [recent, { refetch: refetchRecent }] = createResource(open, async () =>
    (await api.get<ProgramView[]>(`/v1/programs?limit=${FINISHED * 2}`))
      .filter((p) => ended(p.status))
      .slice(0, FINISHED),
  );
  const running = () => (active.error ? [] : (active() ?? []));
  let root: HTMLDivElement | undefined;

  // Work the person started that just ended: tell them, on whatever page they are.
  let before: ProgramView[] | null = null;
  createEffect(
    on(running, (now) => {
      if (before !== null) {
        const mine = me()?.account.id;
        for (const gone of endedSince(before, now)) {
          if (!mine || gone.created_by !== mine) continue;
          void api
            .get<ProgramView>(`/v1/programs/${encodeURIComponent(gone.id)}`)
            .then((done) => {
              const outcome = statusView("program", done.status);
              toast(`${kindLabel(done.kind)}: ${outcome.label.toLowerCase()}`, {
                tone:
                  done.status === "failed"
                    ? "danger"
                    : done.status === "succeeded"
                      ? "success"
                      : "info",
                description:
                  done.status === "failed" && done.last_error
                    ? done.last_error
                    : "Open Activity in the header to see it.",
              });
            })
            .catch(() => {});
        }
      }
      before = now;
      if (open()) void refetchRecent();
    }),
  );

  onMount(() => {
    const onClick = (event: MouseEvent) => {
      if (root && !root.contains(event.target as Node)) setOpen(false);
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape" && open()) {
        setOpen(false);
        root?.querySelector<HTMLButtonElement>("button")?.focus();
      }
    };
    document.addEventListener("click", onClick);
    document.addEventListener("keydown", onKey);
    onCleanup(() => {
      document.removeEventListener("click", onClick);
      document.removeEventListener("keydown", onKey);
    });
  });

  const count = () => running().length;
  return (
    <div class="relative" ref={root}>
      <button
        type="button"
        class="relative rounded-md p-1.5 text-muted-foreground hover:bg-surface-secondary"
        aria-label={`Activity${count() ? ` (${count()} running or waiting)` : ""}`}
        aria-expanded={open()}
        aria-controls={panelId}
        onClick={() => setOpen((o) => !o)}
      >
        <Activity class="h-4 w-4" />
        <Show when={count() > 0}>
          <span class="absolute -top-0.5 -right-0.5 inline-flex h-4 min-w-4 items-center justify-center rounded-full bg-primary px-1 text-[10px] font-semibold text-primary-foreground">
            {count() > 99 ? "99+" : count()}
          </span>
        </Show>
      </button>
      <Show when={open()}>
        <section
          id={panelId}
          aria-label="Activity"
          class="absolute right-0 z-50 mt-2 w-[min(22rem,calc(100vw-2rem))] rounded-lg border border-border bg-popover p-2 text-popover-foreground shadow-lg"
        >
          <div class="flex items-center justify-between px-2 pb-1">
            <span class="text-sm font-semibold">Activity</span>
            <A
              href="/operations"
              class="text-xs font-medium text-primary hover:underline"
              onClick={() => setOpen(false)}
            >
              All operations
            </A>
          </div>
          <div class="max-h-[min(28rem,70vh)] overflow-y-auto">
            <p class="px-2 pt-2 pb-1 text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
              Running or waiting
            </p>
            <Show
              when={running().length > 0}
              fallback={<p class="px-2 py-2 text-sm text-muted-foreground">Nothing is running.</p>}
            >
              <ul>
                <For each={running()}>
                  {(p) => <Row program={p} onOpen={() => setOpen(false)} />}
                </For>
              </ul>
            </Show>
            <p class="px-2 pt-3 pb-1 text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
              Finished
            </p>
            <Show
              when={(recent() ?? []).length > 0}
              fallback={
                <p class="px-2 py-2 text-sm text-muted-foreground">
                  {recent.loading ? "Loading…" : "Nothing has finished yet."}
                </p>
              }
            >
              <ul>
                <For each={recent()}>
                  {(p) => <Row program={p} onOpen={() => setOpen(false)} />}
                </For>
              </ul>
            </Show>
          </div>
        </section>
      </Show>
    </div>
  );
}
