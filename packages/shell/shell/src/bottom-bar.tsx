import {
  type FrontendPlugin,
  fillHref,
  type NavItem,
  type NavScope,
  pinnedFor,
} from "@ever-one/plugin-sdk";
import { cn } from "@ever-one/ui";
import { A } from "@solidjs/router";
import Menu from "lucide-solid/icons/menu";
import Search from "lucide-solid/icons/search";
import { createMemo, For, Show } from "solid-js";
import { Dynamic } from "solid-js/web";

const cell =
  "flex min-h-14 flex-col items-center justify-center gap-0.5 px-1 text-[11px] font-medium focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring";

/**
 * The bar at the bottom of a phone's screen, where the sidebar does not fit: the pages the plugins
 * pin (`pin` on a nav item) for the scope you are in, then Search and the menu that holds
 * everything else. Hidden from `md` up, where the sidebar shows.
 */
export function BottomBar(props: {
  plugins: FrontendPlugin[];
  scope: NavScope;
  current: NavItem | null;
  onSearch: () => void;
  onMenu: () => void;
}) {
  const items = createMemo(() =>
    pinnedFor(props.plugins, props.scope.projectId ? "project" : "workspace", props.scope),
  );
  return (
    <nav
      aria-label="Quick links"
      class="fixed inset-x-0 bottom-0 z-30 border-t border-border bg-background pb-[env(safe-area-inset-bottom)] md:hidden"
    >
      <ul
        class="grid"
        style={{ "grid-template-columns": `repeat(${items().length + 2}, minmax(0, 1fr))` }}
      >
        <For each={items()}>
          {(item) => (
            <li>
              <A
                href={fillHref(item.href, props.scope.projectId)}
                aria-current={props.current === item ? "page" : undefined}
                class={cn(
                  cell,
                  props.current === item ? "text-foreground" : "text-muted-foreground",
                )}
              >
                <Show when={item.icon}>
                  {(icon) => <Dynamic component={icon()} class="h-5 w-5" stroke-width={1.5} />}
                </Show>
                <span class="max-w-full truncate">{item.label}</span>
              </A>
            </li>
          )}
        </For>
        <li>
          <button
            type="button"
            class={cn(cell, "w-full text-muted-foreground")}
            onClick={() => props.onSearch()}
          >
            <Search class="h-5 w-5" stroke-width={1.5} />
            Search
          </button>
        </li>
        <li>
          <button
            type="button"
            class={cn(cell, "w-full text-muted-foreground")}
            onClick={() => props.onMenu()}
          >
            <Menu class="h-5 w-5" stroke-width={1.5} />
            All pages
          </button>
        </li>
      </ul>
    </nav>
  );
}
