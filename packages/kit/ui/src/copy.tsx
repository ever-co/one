import Check from "lucide-solid/icons/check";
import Copy from "lucide-solid/icons/copy";
import { createSignal, type JSX, onCleanup, Show } from "solid-js";
import { cn } from "./cn";
import { toast } from "./toast";

/** Puts text on the clipboard; false when the browser refuses (no permission, an insecure page). */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

/**
 * A small button that copies a value (an id, a hash, a URL, a command). It says "Copied" for a
 * moment, to a screen reader too; a refusal by the browser is a toast, never silence.
 */
export function CopyButton(props: {
  /** What goes on the clipboard. */
  value: string;
  /** What is copied, for the accessible name: "resource id" reads "Copy resource id". */
  label: string;
  /** Text beside the icon (a plain "Copy"); without it the button is the icon alone. */
  children?: JSX.Element;
  class?: string;
}) {
  const [copied, setCopied] = createSignal(false);
  let timer: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(timer));

  const copy = async (event: MouseEvent) => {
    // A copy button inside a clickable row or a link copies; it does not also open the row.
    event.stopPropagation();
    event.preventDefault();
    if (await copyText(props.value)) {
      setCopied(true);
      clearTimeout(timer);
      timer = setTimeout(() => setCopied(false), 1500);
    } else {
      toast("Could not copy", {
        tone: "danger",
        description: "The browser refused access to the clipboard. Select the text and copy it.",
      });
    }
  };

  return (
    <button
      type="button"
      class={cn(
        "inline-flex shrink-0 cursor-pointer items-center gap-1 rounded-md p-1 text-xs text-muted-foreground transition-colors hover:bg-surface-secondary hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
        props.class,
      )}
      // With words on the button its name comes from them (plus what is copied, for a screen
      // reader); an icon alone is named by the label.
      aria-label={props.children ? undefined : `Copy ${props.label}`}
      onClick={(event) => void copy(event)}
    >
      <Show when={copied()} fallback={<Copy class="h-3.5 w-3.5" />}>
        <Check class="h-3.5 w-3.5 text-emerald-700 dark:text-emerald-400" />
      </Show>
      <Show when={props.children}>
        {props.children}
        <span class="sr-only"> {props.label}</span>
      </Show>
      <span class="sr-only" aria-live="polite">
        {copied() ? "Copied" : ""}
      </span>
    </button>
  );
}

/**
 * A value in monospace with its copy button: a resource id, a digest, a command. Long values
 * truncate in the middle of the row, never the button.
 */
export function Copyable(props: { value: string; label: string; class?: string }) {
  return (
    <span class={cn("inline-flex min-w-0 max-w-full items-center gap-1", props.class)}>
      <span class="truncate font-mono text-xs text-muted-foreground">{props.value}</span>
      <CopyButton value={props.value} label={props.label} />
    </span>
  );
}

/**
 * The same action from a terminal (constitution IX: every action exists on every surface): the
 * command in a code line with its copy button.
 */
export function CopyAsCli(props: { command: string; class?: string; label?: string }) {
  return (
    <div
      class={cn(
        "flex min-w-0 items-center gap-2 rounded-md border border-border bg-surface-secondary/60 px-2.5 py-1.5",
        props.class,
      )}
    >
      <span class="shrink-0 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
        {props.label ?? "CLI"}
      </span>
      <code class="min-w-0 flex-1 text-left font-mono text-xs text-foreground [overflow-wrap:anywhere]">
        {props.command}
      </code>
      <CopyButton value={props.command} label="command" />
    </div>
  );
}
