import { A, api, definePlugin, useLiveQuery, useNavigate } from "@ever-one/plugin-sdk";
import { toast } from "@ever-one/ui";
import Bell from "lucide-solid/icons/bell";
import BellRing from "lucide-solid/icons/bell-ring";
import { createSignal, For, lazy, onCleanup, onMount, Show } from "solid-js";
import { type Item, open, Row, topics } from "./items";

export { ago } from "./items";

function BellButton() {
  const navigate = useNavigate();
  const [count] = useLiveQuery(
    () => api.get<{ unread: number }>("/v1/notifications/count"),
    topics,
  );
  const [recent, { refetch }] = useLiveQuery(
    () => api.get<Item[]>("/v1/notifications?limit=8"),
    topics,
  );
  const [openPanel, setOpenPanel] = createSignal(false);
  let root: HTMLDivElement | undefined;

  onMount(() => {
    const onClick = (event: MouseEvent) => {
      if (root && !root.contains(event.target as Node)) setOpenPanel(false);
    };
    document.addEventListener("click", onClick);
    onCleanup(() => document.removeEventListener("click", onClick));
  });

  const readAll = async () => {
    try {
      await api.post("/v1/notifications/read-all");
      refetch();
    } catch (error) {
      toast("Could not mark as read", { description: String(error), tone: "danger" });
    }
  };

  return (
    <div class="relative" ref={root}>
      <button
        type="button"
        class="relative rounded-md p-1.5 text-muted-foreground hover:bg-surface-secondary"
        aria-label={`Notifications${count()?.unread ? ` (${count()?.unread} unread)` : ""}`}
        aria-expanded={openPanel()}
        onClick={() => setOpenPanel((o) => !o)}
      >
        <Bell class="h-4 w-4" />
        <Show when={(count()?.unread ?? 0) > 0}>
          <span class="absolute -top-0.5 -right-0.5 inline-flex h-4 min-w-4 items-center justify-center rounded-full bg-primary px-1 text-[10px] font-semibold text-primary-foreground">
            {(count()?.unread ?? 0) > 99 ? "99+" : count()?.unread}
          </span>
        </Show>
      </button>
      <Show when={openPanel()}>
        <div class="absolute right-0 z-50 mt-2 w-80 rounded-lg border border-border bg-popover p-2 text-popover-foreground shadow-lg">
          <div class="flex items-center justify-between px-2 pb-2">
            <span class="text-sm font-semibold">Notifications</span>
            <button
              type="button"
              class="text-xs text-muted-foreground hover:text-foreground"
              onClick={readAll}
            >
              Mark all read
            </button>
          </div>
          <Show
            when={(recent() ?? []).length > 0}
            fallback={
              <p class="px-2 py-6 text-center text-sm text-muted-foreground">All caught up.</p>
            }
          >
            <For each={recent()}>
              {(item) => (
                <Row
                  item={item}
                  onOpen={(i) => {
                    setOpenPanel(false);
                    void open(i, navigate);
                  }}
                />
              )}
            </For>
          </Show>
          <div class="mt-1 border-t border-border px-2 pt-2">
            <A
              href="/notifications"
              class="text-xs font-medium text-primary hover:underline"
              onClick={() => setOpenPanel(false)}
            >
              View all
            </A>
          </div>
        </div>
      </Show>
    </div>
  );
}

export default definePlugin({
  id: "notifications",
  name: "Notifications",
  routes: [
    { path: "/notifications", component: lazy(() => import("./pages/inbox")) },
    { path: "/notifications/settings", component: lazy(() => import("./pages/settings")) },
    {
      path: "/settings/notifications",
      component: lazy(() => import("./pages/team-notifications")),
    },
  ],
  nav: [
    {
      label: "Notifications",
      href: "/settings/notifications",
      icon: BellRing,
      group: "team",
      order: 270,
      permission: "notifications:manage",
    },
  ],
  headerActions: [BellButton],
  commands: () => [
    { label: "Notifications", href: "/notifications" },
    { label: "Your notification settings", hint: "Account", href: "/notifications/settings" },
    { label: "Notification channels and rules", hint: "Team", href: "/settings/notifications" },
  ],
});
