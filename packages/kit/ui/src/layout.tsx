import BookOpen from "lucide-solid/icons/book-open";
import { type JSX, Show } from "solid-js";
import { cn } from "./cn";
import { CopyAsCli } from "./copy";

export type Tone = "primary" | "success" | "info" | "warning" | "danger" | "accent" | "neutral";

const toneTile: Record<Tone, string> = {
  primary: "bg-primary/10 border-primary/20 text-primary",
  success: "bg-success/10 border-success/20 text-emerald-600 dark:text-emerald-400",
  info: "bg-info/10 border-info/20 text-blue-600 dark:text-blue-400",
  warning: "bg-warning/10 border-warning/20 text-amber-600 dark:text-amber-400",
  danger: "bg-destructive/10 border-destructive/20 text-destructive",
  accent: "bg-accent-indigo/10 border-accent-indigo/20 text-accent-indigo",
  neutral: "bg-surface-secondary border-border text-muted-foreground",
};

/** The page header: tinted icon tile, title, subtitle, right-aligned actions (design.md §4). */
export function PageHeader(props: {
  title: string;
  description?: string;
  icon?: JSX.Element;
  tone?: Tone;
  actions?: JSX.Element;
  /** The local `0` command that does the same (rule R3: every view says how to do it locally). */
  local?: string;
  /** The page of the documentation site about this page (`platform/resources`): a "Docs" link. */
  docs?: string;
}) {
  return (
    <div class="mb-6 flex flex-wrap items-start justify-between gap-4">
      <div class="flex min-w-0 items-start gap-3">
        <Show when={props.icon}>
          <div
            class={cn(
              "flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border",
              toneTile[props.tone ?? "primary"],
            )}
            aria-hidden="true"
          >
            {props.icon}
          </div>
        </Show>
        <div class="min-w-0">
          <h1 class="truncate text-2xl font-semibold tracking-tight">{props.title}</h1>
          <Show when={props.description}>
            <p class="mt-1 max-w-2xl text-sm text-muted-foreground">{props.description}</p>
          </Show>
          <Show when={props.local}>
            <p class="mt-1 text-xs text-muted-foreground">
              Or locally: <code class="font-mono">{props.local}</code> in a clone of the repository
            </p>
          </Show>
          <Show when={props.docs}>
            {(page) => (
              <a
                href={docsHref(page())}
                target="_blank"
                rel="noreferrer"
                class="mt-1 inline-flex items-center gap-1 text-xs text-primary underline-offset-4 hover:underline"
              >
                <BookOpen class="h-3.5 w-3.5" />
                Docs<span class="sr-only">: {props.title} (opens in a new tab)</span>
              </a>
            )}
          </Show>
        </div>
      </div>
      <Show when={props.actions}>
        {/* On a phone the actions wrap under the title instead of running off the screen. */}
        <div class="flex min-w-0 flex-wrap items-center gap-2 sm:shrink-0">{props.actions}</div>
      </Show>
    </div>
  );
}

/** The documentation site; a page is `docsHref("platform/resources")`. */
export const DOCS_ORIGIN = "https://one-docs.ever.co";

export function docsHref(page: string): string {
  return `${DOCS_ORIGIN}/${page.replace(/^\/+/, "")}`;
}

/**
 * Centred empty state (design.md §4). A list that is empty says what belongs there and gives the
 * first step: a primary `action`, the same step as a command (`local`) and where to read more
 * (`docs`, a page of the documentation site). Its title is an `h2` under the page's `h1`;
 * `level={1}` when the empty state is the whole page (a 404), so the page has an `h1`.
 */
export function EmptyState(props: {
  title: string;
  description?: string;
  icon?: JSX.Element;
  action?: JSX.Element;
  /** The command that does the first step from a terminal. */
  local?: string;
  /** A documentation page (`platform/resources`) and what the link says (default "Read the docs"). */
  docs?: { page: string; label?: string };
  class?: string;
  level?: 1 | 2;
}) {
  return (
    <div class={cn("flex flex-col items-center px-4 py-12 text-center", props.class)}>
      <Show when={props.icon}>
        <div class="mb-4 flex h-12 w-12 items-center justify-center rounded-full bg-surface-secondary text-muted-foreground">
          {props.icon}
        </div>
      </Show>
      <Show
        when={props.level === 1}
        fallback={<h2 class="text-lg font-semibold">{props.title}</h2>}
      >
        <h1 class="text-lg font-semibold">{props.title}</h1>
      </Show>
      <Show when={props.description}>
        <p class="mt-1 max-w-sm text-sm text-muted-foreground">{props.description}</p>
      </Show>
      <Show when={props.action || props.docs}>
        <div class="mt-5 flex flex-wrap items-center justify-center gap-x-4 gap-y-2">
          {props.action}
          <Show when={props.docs}>
            {(docs) => (
              <a
                href={docsHref(docs().page)}
                target="_blank"
                rel="noreferrer"
                class="inline-flex items-center gap-1 text-sm text-primary underline-offset-4 hover:underline"
              >
                <BookOpen class="h-3.5 w-3.5" />
                {docs().label ?? "Read the docs"}
                <span class="sr-only"> (opens in a new tab)</span>
              </a>
            )}
          </Show>
        </div>
      </Show>
      <Show when={props.local}>
        {(command) => <CopyAsCli class="mt-4 max-w-full" command={command()} />}
      </Show>
    </div>
  );
}

/** A stat tile for dashboard grids (`grid-cols-2 @xl/main:grid-cols-4 gap-3`). */
export function StatTile(props: {
  label: string;
  value: JSX.Element;
  icon?: JSX.Element;
  tone?: Tone;
  hint?: string;
}) {
  return (
    <div class="relative overflow-hidden rounded-xl border border-border bg-card px-3 py-3 transition-[border-color,box-shadow] hover:border-primary/30 hover:shadow-sm">
      <div class="flex items-center gap-2">
        <Show when={props.icon}>
          <span
            class={cn(
              "flex h-7 w-7 items-center justify-center rounded-lg border",
              toneTile[props.tone ?? "primary"],
            )}
          >
            {props.icon}
          </span>
        </Show>
        <span class="text-xl font-semibold tracking-tight tabular-nums">{props.value}</span>
      </div>
      <p class="mt-1.5 text-xs text-muted-foreground">{props.label}</p>
      <Show when={props.hint}>
        <p class="mt-0.5 text-[11px] text-subtle-foreground">{props.hint}</p>
      </Show>
    </div>
  );
}

// ── Tables ──────────────────────────────────────────────────────────────────

export function Table(props: { children: JSX.Element; class?: string }) {
  return (
    <div class={cn("overflow-x-auto rounded-lg border border-border/60", props.class)}>
      <table class="w-full border-collapse text-xs">{props.children}</table>
    </div>
  );
}

export function THead(props: { children: JSX.Element }) {
  return (
    <thead class="bg-surface-secondary/60 text-[11px] uppercase tracking-wide text-subtle-foreground">
      {props.children}
    </thead>
  );
}

export function Th(props: { children?: JSX.Element; class?: string; align?: "left" | "right" }) {
  return (
    <th
      scope="col"
      class={cn(
        "px-3 py-2 font-medium",
        props.align === "right" ? "text-right" : "text-left",
        props.class,
      )}
    >
      {props.children}
    </th>
  );
}

export function Tr(props: {
  children: JSX.Element;
  class?: string;
  onClick?: (event: MouseEvent) => void;
}) {
  return (
    <tr
      class={cn(
        "border-t border-border/60 transition-colors hover:bg-surface-secondary/40",
        props.onClick && "cursor-pointer",
        props.class,
      )}
      onClick={props.onClick}
    >
      {props.children}
    </tr>
  );
}

export function Td(props: { children?: JSX.Element; class?: string; align?: "left" | "right" }) {
  return (
    <td class={cn("px-3 py-2", props.align === "right" && "text-right", props.class)}>
      {props.children}
    </td>
  );
}
