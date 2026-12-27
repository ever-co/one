import { For, type JSX, Match, Show, Switch } from "solid-js";
import { cn } from "./cn";
import { CopyButton } from "./copy";

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

const isBranch = (value: unknown): value is Json[] | { [key: string]: Json } =>
  typeof value === "object" && value !== null;

const entriesOf = (value: Json[] | { [key: string]: Json }): [string | null, Json][] =>
  Array.isArray(value) ? value.map((v) => [null, v]) : Object.entries(value);

/** `"key": ` in front of a member of an object; nothing in front of an array's item. */
function KeyName(props: { name: string | null }) {
  return (
    <Show when={props.name !== null}>
      <span class="text-foreground">{JSON.stringify(props.name)}</span>
      <span class="text-subtle-foreground">: </span>
    </Show>
  );
}

function Leaf(props: { value: Json }) {
  return (
    <Switch fallback={<span class="text-subtle-foreground">null</span>}>
      <Match when={typeof props.value === "string"}>
        <span class="text-emerald-700 dark:text-emerald-400">{JSON.stringify(props.value)}</span>
      </Match>
      <Match when={typeof props.value === "number"}>
        <span class="text-blue-600 dark:text-blue-400">{String(props.value)}</span>
      </Match>
      <Match when={typeof props.value === "boolean"}>
        <span class="text-amber-700 dark:text-amber-400">{String(props.value)}</span>
      </Match>
    </Switch>
  );
}

function Node(props: {
  name: string | null;
  value: Json;
  depth: number;
  openDepth: number;
  last: boolean;
}): JSX.Element {
  const comma = () => (props.last ? "" : ",");
  return (
    <Show
      when={isBranch(props.value) && entriesOf(props.value).length > 0 ? props.value : null}
      fallback={
        <div>
          <KeyName name={props.name} />
          <Show when={isBranch(props.value)} fallback={<Leaf value={props.value} />}>
            <span class="text-subtle-foreground">{Array.isArray(props.value) ? "[]" : "{}"}</span>
          </Show>
          <span class="text-subtle-foreground">{comma()}</span>
        </div>
      }
    >
      {(branch) => {
        const list = () => Array.isArray(branch());
        const items = () => entriesOf(branch());
        return (
          <details open={props.depth < props.openDepth} class="group/node">
            <summary class="cursor-pointer list-none rounded-sm marker:hidden hover:bg-surface-secondary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring [&::-webkit-details-marker]:hidden">
              <span
                class="mr-1 inline-block w-2 text-subtle-foreground transition-transform group-open/node:rotate-90"
                aria-hidden="true"
              >
                ›
              </span>
              <KeyName name={props.name} />
              <span class="text-subtle-foreground">{list() ? "[" : "{"}</span>
              <span class="text-subtle-foreground group-open/node:hidden">
                {" "}
                {items().length} {list() ? "items" : "keys"} {list() ? "]" : "}"}
                {comma()}
              </span>
            </summary>
            <div class="ml-3 border-l border-border/60 pl-3">
              <For each={items()}>
                {([key, value], index) => (
                  <Node
                    name={key}
                    value={value}
                    depth={props.depth + 1}
                    openDepth={props.openDepth}
                    last={index() === items().length - 1}
                  />
                )}
              </For>
            </div>
            <div class="text-subtle-foreground">
              <span class="mr-1 inline-block w-2" aria-hidden="true" />
              {list() ? "]" : "}"}
              {comma()}
            </div>
          </details>
        );
      }}
    </Show>
  );
}

/**
 * A read-only viewer for what the platform stores as JSON or text: a resource's spec, a release, a
 * plan, an operation's payload, a log tail. A JSON `value` folds node by node (native `details`,
 * so the keyboard opens and closes them); `text` shows as it is. The copy button copies the whole
 * document, folded or not. The body scrolls inside its own region, which the keyboard can focus.
 */
export function CodeView(props: {
  /** What this is, for the header and the accessible names: "Spec", "Release". */
  label: string;
  /** A JSON value, shown as a folding tree. */
  value?: unknown;
  /** Plain text, shown as it is (used when `value` is absent). */
  text?: string;
  /** Levels open at first (default 2). */
  openDepth?: number;
  /** The body's height limit (default `max-h-96`). */
  heightClass?: string;
  class?: string;
}) {
  let body: HTMLElement | undefined;
  const json = () => props.value !== undefined;
  const source = () => (json() ? JSON.stringify(props.value, null, 2) : (props.text ?? ""));
  const foldable = () => json() && isBranch(props.value);
  const setAll = (open: boolean) => {
    for (const node of body?.querySelectorAll("details") ?? []) node.open = open;
  };
  const tool =
    "cursor-pointer rounded-md px-1.5 py-1 text-xs text-muted-foreground hover:bg-surface-secondary hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring";

  return (
    <div class={cn("overflow-hidden rounded-lg border border-border bg-card", props.class)}>
      <div class="flex items-center justify-between gap-2 border-b border-border bg-surface-secondary/60 px-3 py-1.5">
        <span class="text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
          {props.label}
        </span>
        <div class="flex items-center gap-1">
          <Show when={foldable()}>
            <button type="button" class={tool} onClick={() => setAll(true)}>
              Expand all
            </button>
            <button type="button" class={tool} onClick={() => setAll(false)}>
              Collapse all
            </button>
          </Show>
          <CopyButton value={source()} label={props.label.toLowerCase()}>
            Copy
          </CopyButton>
        </div>
      </div>
      {/* A scrolling region takes focus so the keyboard can scroll it (axe scrollable-region-focusable). */}
      <section
        ref={body}
        aria-label={props.label}
        tabindex="0"
        class={cn(
          "overflow-auto px-3 py-2 font-mono text-xs leading-5 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring",
          props.heightClass ?? "max-h-96",
        )}
      >
        <Show
          when={json()}
          fallback={<pre class="whitespace-pre-wrap break-words">{props.text ?? ""}</pre>}
        >
          <Node
            name={null}
            value={props.value as Json}
            depth={0}
            openDepth={props.openDepth ?? 2}
            last
          />
        </Show>
      </section>
    </div>
  );
}
