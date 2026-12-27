import { type JSX, Show } from "solid-js";
import { cn } from "./cn";
import { Card, CardContent, CardHeader, CardTitle } from "./primitives";

/**
 * A summary card for an overview: a title with an icon, the content (numbers, a short list), and
 * one link to where the full view is. Overview pages are grids of these, one per part of the
 * platform, contributed by the plugin that owns the data.
 */
export function SummaryCard(props: {
  title: string;
  icon?: JSX.Element;
  /** The way to the full view: a link the card's owner renders (`<A href>`). */
  link?: JSX.Element;
  children: JSX.Element;
  class?: string;
}) {
  return (
    <Card class={cn("flex h-full flex-col", props.class)}>
      <CardHeader class="flex-row items-center justify-between gap-3 pb-2">
        <div class="flex min-w-0 items-center gap-2">
          <Show when={props.icon}>
            <span class="text-muted-foreground" aria-hidden="true">
              {props.icon}
            </span>
          </Show>
          <CardTitle class="truncate text-sm">{props.title}</CardTitle>
        </div>
        <Show when={props.link}>
          <span class="shrink-0 text-xs">{props.link}</span>
        </Show>
      </CardHeader>
      <CardContent class="flex-1 space-y-3">{props.children}</CardContent>
    </Card>
  );
}

/** A number with what it counts, for a summary card's row of figures. */
export function Figure(props: { value: JSX.Element; label: string; class?: string }) {
  return (
    <div class={cn("min-w-0", props.class)}>
      <p class="text-2xl font-semibold tracking-tight tabular-nums">{props.value}</p>
      <p class="truncate text-xs text-muted-foreground">{props.label}</p>
    </div>
  );
}
