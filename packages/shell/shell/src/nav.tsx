import { fillHref, type NavItem, type NavPart } from "@ever-one/plugin-sdk";
import { cn, Tooltip } from "@ever-one/ui";
import { A, useLocation } from "@solidjs/router";
import ChevronDown from "lucide-solid/icons/chevron-down";
import { createUniqueId, For, Show } from "solid-js";
import { Dynamic } from "solid-js/web";

/** `href` keeping the header's environment (`?env=`) for pages that filter by it. */
function withEnvironment(href: string, item: NavItem, search: string): string {
  if (!item.environments) return href;
  const env = new URLSearchParams(search).get("env");
  return env ? `${href}?env=${encodeURIComponent(env)}` : href;
}

function NavLink(props: {
  item: NavItem;
  collapsed: boolean;
  projectId: string | null;
  active: boolean;
}) {
  const location = useLocation();
  const href = () =>
    withEnvironment(fillHref(props.item.href, props.projectId), props.item, location.search);
  const count = () => props.item.badge?.() || 0;
  const named = () => (count() ? `${props.item.label}, ${count()}` : props.item.label);
  const link = (
    <A
      href={href()}
      class={cn(
        "flex items-center rounded-sm text-sm transition-colors",
        props.collapsed ? "h-8 w-8 justify-center" : "gap-3 px-4 py-2",
        props.active
          ? "bg-surface-secondary font-medium text-foreground"
          : "text-muted-foreground hover:bg-surface-secondary hover:text-foreground",
      )}
      aria-current={props.active ? "page" : undefined}
      aria-label={props.collapsed || count() ? named() : undefined}
    >
      <Show when={props.item.icon}>
        {(icon) => (
          <span class="relative shrink-0">
            <Dynamic component={icon()} class="h-5 w-5" stroke-width={1.5} />
            <Show when={props.collapsed && count()}>
              <span class="absolute -top-1 -right-1 h-2 w-2 rounded-full bg-primary" />
            </Show>
          </span>
        )}
      </Show>
      <Show when={!props.collapsed}>
        <span class="truncate">{props.item.label}</span>
        <Show when={count()}>
          <span class="ml-auto rounded-full bg-primary px-1.5 text-xs font-medium text-primary-foreground tabular-nums">
            {count()}
          </span>
        </Show>
      </Show>
    </A>
  );
  return (
    <Show when={props.collapsed} fallback={link}>
      <Tooltip content={named()} placement="right">
        {link}
      </Tooltip>
    </Show>
  );
}

/**
 * One block of the sidebar: a group's navigation (the project's, the team's, team settings) as
 * its top items and then its sections, under an optional title. A block that is not the scope
 * you are in can fold, so every group stays one click away instead of being swapped out.
 */
export function NavBlock(props: {
  /** The block's heading; none for the only block of a team-wide page. */
  title?: string;
  /** What the block is about, after the title (the project's name). */
  subject?: string;
  parts: NavPart[];
  /** The sidebar is the icon rail. */
  collapsed: boolean;
  projectId: string | null;
  current: NavItem | null;
  /** The heading folds the block. */
  foldable?: boolean;
  open?: boolean;
  onToggle?: () => void;
}) {
  const id = createUniqueId();
  const open = () => !props.foldable || props.open !== false;
  const heading =
    "px-4 pt-3 pb-1 text-[11px] font-semibold uppercase tracking-wide text-muted-foreground";
  return (
    <Show when={props.parts.length > 0}>
      <div>
        <Show when={props.title && !props.collapsed}>
          <Show
            when={props.foldable}
            fallback={
              <p class={cn(heading, "flex items-baseline gap-1.5")}>
                <span class="shrink-0">{props.title}</span>
                <Show when={props.subject}>
                  <span class="truncate font-medium normal-case tracking-normal text-foreground">
                    {props.subject}
                  </span>
                </Show>
              </p>
            }
          >
            <button
              type="button"
              class={cn(
                heading,
                "flex w-full cursor-pointer items-center justify-between rounded-sm text-left hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
              )}
              aria-expanded={open()}
              aria-controls={id}
              onClick={() => props.onToggle?.()}
            >
              {props.title}
              <ChevronDown
                class={cn("h-3.5 w-3.5 transition-transform", !open() && "-rotate-90")}
              />
            </button>
          </Show>
        </Show>
        {/* The icon rail has no headings: it shows the blocks that are open, parts divided by a rule. */}
        <Show when={open()}>
          <div id={id} class="space-y-0.5">
            <For each={props.parts}>
              {(part, index) => (
                <>
                  <Show when={props.collapsed && index() > 0}>
                    <hr class="mx-auto my-1.5 h-px w-6 border-0 bg-sidebar-border" />
                  </Show>
                  <Show when={part.section && !props.collapsed}>
                    <p class="px-4 pt-2.5 pb-0.5 text-[11px] font-medium text-subtle-foreground">
                      {part.section?.label}
                    </p>
                  </Show>
                  <For each={part.items}>
                    {(item) => (
                      <NavLink
                        item={item}
                        collapsed={props.collapsed}
                        projectId={props.projectId}
                        active={props.current === item}
                      />
                    )}
                  </For>
                </>
              )}
            </For>
          </div>
        </Show>
      </div>
    </Show>
  );
}
