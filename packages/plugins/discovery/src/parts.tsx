/**
 * Small pieces the Found page, the item panel and the plan sheet share: a state, a note, a fact.
 * Everything here is drawn with the kit's components (`StatusChip`, `Badge`).
 */
import { Badge, StatusChip } from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import { ErrorBoundary, For, type JSX, Match, Show, Switch } from "solid-js";
import {
  hasState,
  type Item,
  type Note,
  portWords,
  record,
  stateView,
  text,
  valueWords,
  variables,
} from "./model";
import { noteWords } from "./notes";

/**
 * Text that came from a place (a name, a fact): as text, isolated from the direction of the text
 * around it, so a name in another script, or one that tries to reverse the line, stays inside its
 * own box.
 */
export function Words(props: { value: unknown; class?: string }) {
  return <bdi class={props.class}>{text(props.value)}</bdi>;
}

/** What shows instead of an item that could not be drawn: quiet, with its key as plain text. */
export function CouldNotShow(props: { itemKey: unknown }) {
  return (
    <span class="text-xs text-muted-foreground" data-could-not-show>
      This item could not be shown{" "}
      <code class="font-mono">
        <Words value={props.itemKey} />
      </code>
    </span>
  );
}

/**
 * Draws `children` for one item; if anything in them throws (data of a shape nobody expected), it
 * draws `CouldNotShow` (or a dash, `quiet`) instead, and the rest of the page stays.
 */
export function Guard(props: { itemKey: unknown; quiet?: boolean; children: JSX.Element }) {
  return (
    <ErrorBoundary
      fallback={() =>
        props.quiet ? (
          <span class="text-muted-foreground" aria-hidden="true">
            —
          </span>
        ) : (
          <CouldNotShow itemKey={props.itemKey} />
        )
      }
    >
      {props.children}
    </ErrorBoundary>
  );
}

/** An item's state, in the console's status vocabulary; nothing for a kind that does not run. */
export function ItemState(props: { item: Pick<Item, "kind" | "state" | "gone_at"> }) {
  const view = () => stateView(props.item);
  return (
    <Show
      when={hasState(props.item)}
      fallback={
        <span class="text-muted-foreground">
          <span aria-hidden="true">—</span>
          <span class="sr-only">No state: it does not run</span>
        </span>
      }
    >
      <StatusChip tone={view().tone} label={view().label} icon={view().icon} />
    </Show>
  );
}

/**
 * A note as a badge: its words, tinted by how much it matters (never colour alone). `place` is
 * the item's place kind (`source_kind`): a cluster's notes are worded for a cluster.
 */
export function NoteChip(props: { note: Note; kind?: string; place?: string }) {
  const words = () => noteWords(props.note, props.kind, props.place);
  const icon = () =>
    words().tone === "danger" ? "error" : words().tone === "warning" ? "warning" : "dot";
  return <StatusChip tone={words().tone} label={words().label} icon={icon()} />;
}

/** A note with its explanation, for the panel and the plan. */
export function NoteLine(props: { note: Note; kind?: string; place?: string }) {
  const words = () => noteWords(props.note, props.kind, props.place);
  return (
    <li class="flex flex-col gap-1 sm:flex-row sm:items-start sm:gap-3">
      <span class="shrink-0">
        <NoteChip note={props.note} kind={props.kind} place={props.place} />
      </span>
      <span class="text-sm text-muted-foreground">{words().explain}</span>
    </li>
  );
}

/**
 * One fact, readable: variables as names (a name that looks like a secret is marked; a value is
 * never shown, because the scan never reads one), published ports as `8080→80`, lists joined.
 */
export function FactValue(props: { name: string; value: unknown }) {
  return (
    <Switch fallback={<Words class="break-words" value={valueWords(props.name, props.value)} />}>
      <Match when={props.name === "env"}>
        <div>
          <ul class="flex flex-wrap gap-1.5">
            <For each={variables(props.value)}>
              {(v) => (
                <li class="inline-flex items-center gap-1">
                  <code class="rounded bg-surface-secondary px-1.5 py-0.5 font-mono text-xs">
                    <Words value={v.name} />
                  </code>
                  <Show when={v.secret}>
                    <Badge tone="warning">
                      <KeyRound class="h-3 w-3" aria-hidden="true" />
                      looks like a secret
                    </Badge>
                  </Show>
                </li>
              )}
            </For>
          </ul>
          <p class="mt-1 text-xs text-muted-foreground">
            Names only: the scan never reads a variable's value.
          </p>
        </div>
      </Match>
      <Match when={props.name === "ports" && Array.isArray(props.value)}>
        <ul class="flex flex-wrap gap-1.5">
          <For each={props.value as unknown[]}>
            {(p) => (
              <li>
                <code class="rounded bg-surface-secondary px-1.5 py-0.5 font-mono text-xs">
                  <Words value={portWords(p)} />
                </code>
              </li>
            )}
          </For>
        </ul>
      </Match>
      <Match when={Object.keys(record(props.value)).length > 0}>
        <dl class="grid grid-cols-[minmax(5rem,auto)_1fr] gap-x-3 gap-y-0.5 text-xs">
          <For each={Object.entries(record(props.value))}>
            {([key, value]) => (
              <>
                <dt class="font-mono text-muted-foreground">
                  <Words value={key} />
                </dt>
                <dd class="min-w-0 break-words">
                  <Words value={valueWords(key, value)} />
                </dd>
              </>
            )}
          </For>
        </dl>
      </Match>
    </Switch>
  );
}
