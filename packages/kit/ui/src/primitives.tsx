import { type JSX, Show, splitProps } from "solid-js";
import { cn } from "./cn";

// ── Spinner ─────────────────────────────────────────────────────────────────

export function Spinner(props: { class?: string }) {
  return (
    <svg
      class={cn("animate-spin text-current", props.class ?? "h-4 w-4")}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
    >
      <circle class="opacity-25" cx="12" cy="12" r="10" stroke="currentColor" stroke-width="4" />
      <path class="opacity-75" fill="currentColor" d="M4 12a8 8 0 018-8v4a4 4 0 00-4 4H4z" />
    </svg>
  );
}

// ── Inputs ──────────────────────────────────────────────────────────────────

const field =
  "w-full rounded-lg border border-input bg-card px-4 py-2 text-sm text-foreground placeholder:text-subtle-foreground transition-colors hover:border-border-strong focus:border-primary focus:outline-none focus:ring-2 focus:ring-primary/20 disabled:cursor-not-allowed disabled:opacity-50 aria-[invalid=true]:border-destructive/50";

export function Input(props: JSX.InputHTMLAttributes<HTMLInputElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return <input class={cn(field, "h-9", local.class)} {...rest} />;
}

export function Textarea(props: JSX.TextareaHTMLAttributes<HTMLTextAreaElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return <textarea class={cn(field, "min-h-20", local.class)} {...rest} />;
}

export function NativeSelect(props: JSX.SelectHTMLAttributes<HTMLSelectElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return <select class={cn(field, "h-9 py-0 pr-8", local.class)} {...rest} />;
}

export function Label(props: JSX.LabelHTMLAttributes<HTMLLabelElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return (
    // biome-ignore lint/a11y/noLabelWithoutControl: callers pass `for` or nest the control
    <label class={cn("mb-2 block text-xs font-medium text-foreground", local.class)} {...rest} />
  );
}

/** A labelled control with an optional hint and error. */
export function Field(props: {
  label: string;
  for: string;
  hint?: string;
  error?: string | null;
  children: JSX.Element;
}) {
  return (
    <div class="space-y-0">
      <Label for={props.for}>{props.label}</Label>
      {props.children}
      <Show when={props.error}>
        <p class="mt-1.5 text-sm text-destructive" role="alert">
          {props.error}
        </p>
      </Show>
      <Show when={!props.error && props.hint}>
        <p class="mt-1.5 text-xs text-muted-foreground">{props.hint}</p>
      </Show>
    </div>
  );
}

// ── Card ────────────────────────────────────────────────────────────────────

export function Card(props: JSX.HTMLAttributes<HTMLDivElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return (
    <div
      class={cn("rounded-lg border border-border bg-card text-card-foreground", local.class)}
      {...rest}
    />
  );
}

export function CardHeader(props: JSX.HTMLAttributes<HTMLDivElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return <div class={cn("flex flex-col gap-1 p-5 pb-3", local.class)} {...rest} />;
}

/** A card's heading: an `h2`, since a card is a section under the page's `h1` (axe
 * `heading-order`); `level={3}` for a card nested inside another section. */
export function CardTitle(props: JSX.HTMLAttributes<HTMLHeadingElement> & { level?: 2 | 3 }) {
  const [local, rest] = splitProps(props, ["class", "level"]);
  const classes = () => cn("text-base font-semibold", local.class);
  return local.level === 3 ? (
    <h3 class={classes()} {...rest} />
  ) : (
    <h2 class={classes()} {...rest} />
  );
}

export function CardDescription(props: JSX.HTMLAttributes<HTMLParagraphElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return <p class={cn("text-sm text-muted-foreground", local.class)} {...rest} />;
}

export function CardContent(props: JSX.HTMLAttributes<HTMLDivElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return <div class={cn("p-5 pt-0", local.class)} {...rest} />;
}

export function CardFooter(props: JSX.HTMLAttributes<HTMLDivElement>) {
  const [local, rest] = splitProps(props, ["class"]);
  return (
    <div
      class={cn("flex items-center justify-end gap-3 border-t border-border p-4", local.class)}
      {...rest}
    />
  );
}

// ── Badge ───────────────────────────────────────────────────────────────────

export type BadgeTone = "neutral" | "primary" | "success" | "warning" | "danger" | "info";

const badgeTones: Record<BadgeTone, string> = {
  neutral: "bg-surface-secondary text-muted-foreground",
  primary: "bg-primary/10 text-primary",
  success: "bg-success/15 text-emerald-700 dark:text-emerald-400",
  warning: "bg-warning/15 text-amber-700 dark:text-amber-400",
  danger: "bg-destructive/10 text-destructive",
  info: "bg-info/10 text-blue-600 dark:text-blue-400",
};

export function Badge(props: { tone?: BadgeTone; class?: string; children: JSX.Element }) {
  return (
    <span
      class={cn(
        "inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-xs font-medium",
        badgeTones[props.tone ?? "neutral"],
        props.class,
      )}
    >
      {props.children}
    </span>
  );
}

// ── Misc ────────────────────────────────────────────────────────────────────

export function Skeleton(props: { class?: string }) {
  return <div class={cn("animate-pulse rounded-md bg-surface-secondary", props.class)} />;
}

export function Separator(props: { class?: string; vertical?: boolean }) {
  return (
    <hr
      aria-orientation={props.vertical ? "vertical" : "horizontal"}
      class={cn(
        "shrink-0 border-0 bg-border",
        props.vertical ? "h-full w-px" : "h-px w-full",
        props.class,
      )}
    />
  );
}

export function Avatar(props: {
  name: string;
  src?: string | null;
  size?: number;
  class?: string;
}) {
  const initials = () =>
    props.name
      .split(/\s+/)
      .filter(Boolean)
      .slice(0, 2)
      .map((part) => part[0]?.toUpperCase() ?? "")
      .join("") || "?";
  const size = () => props.size ?? 32;
  return (
    <span
      class={cn(
        "inline-flex shrink-0 items-center justify-center overflow-hidden rounded-full bg-surface-tertiary text-xs font-medium text-foreground",
        props.class,
      )}
      style={{ width: `${size()}px`, height: `${size()}px` }}
      title={props.name}
    >
      <Show when={props.src} fallback={initials()}>
        {(src) => <img src={src()} alt={props.name} class="h-full w-full object-cover" />}
      </Show>
    </span>
  );
}

export type AlertTone = "info" | "success" | "warning" | "danger";

const alertTones: Record<AlertTone, string> = {
  info: "bg-info/10 border-info/20 text-foreground",
  success: "bg-success/10 border-success/20 text-foreground",
  warning: "bg-warning/10 border-warning/20 text-foreground",
  danger: "bg-destructive/10 border-destructive/20 text-destructive",
};

export function Alert(props: {
  tone?: AlertTone;
  title?: string;
  children?: JSX.Element;
  class?: string;
}) {
  return (
    <div
      role={props.tone === "danger" ? "alert" : "status"}
      class={cn(
        "rounded-lg border px-4 py-3 text-sm",
        alertTones[props.tone ?? "info"],
        props.class,
      )}
    >
      <Show when={props.title}>
        <p class="font-medium">{props.title}</p>
      </Show>
      {props.children}
    </div>
  );
}

/** Small-caps section label (design.md §2). */
export function Eyebrow(props: { children: JSX.Element; class?: string }) {
  return (
    <p
      class={cn(
        "text-[11px] font-medium uppercase tracking-wide text-subtle-foreground",
        props.class,
      )}
    >
      {props.children}
    </p>
  );
}

export function Kbd(props: { children: JSX.Element }) {
  return (
    <kbd class="rounded border border-border bg-surface-secondary px-1.5 py-0.5 font-mono text-[10px] text-muted-foreground">
      {props.children}
    </kbd>
  );
}
