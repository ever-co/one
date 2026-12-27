import { api, useLiveQuery, useNavigate } from "@ever-one/plugin-sdk";
import { Button, EmptyState, LinkButton, PageHeader, Spinner, Tabs } from "@ever-one/ui";
import Bell from "lucide-solid/icons/bell";
import { createSignal, For, Show } from "solid-js";
import { type Item, open, Row, topics } from "../items";

export default function Inbox() {
  const navigate = useNavigate();
  const [filter, setFilter] = createSignal("all");
  const [items, { refetch }] = useLiveQuery(
    () =>
      api.get<Item[]>(`/v1/notifications?limit=100${filter() === "unread" ? "&unread=true" : ""}`),
    topics,
  );
  return (
    <>
      <PageHeader
        title="Notifications"
        description="Team changes and anything a plugin wants you to know."
        icon={<Bell class="h-4 w-4" />}
        actions={
          <div class="flex gap-2">
            <LinkButton variant="ghost" size="sm" href="/notifications/settings">
              Settings
            </LinkButton>
            <Button
              variant="secondary"
              size="sm"
              onClick={() => void api.post("/v1/notifications/read-all").then(() => refetch())}
            >
              Mark all read
            </Button>
          </div>
        }
      />
      <div class="mb-4">
        <Tabs
          segmented
          value={filter()}
          onChange={setFilter}
          tabs={[
            { value: "all", label: "All" },
            { value: "unread", label: "Unread" },
          ]}
        />
      </div>
      <Show when={!items.loading || items()} fallback={<Spinner />}>
        <Show
          when={(items() ?? []).length > 0}
          fallback={<EmptyState title="Nothing here" description="You're all caught up." />}
        >
          <div class="rounded-lg border border-border bg-card p-1">
            <For each={items()}>
              {(item) => <Row item={item} onOpen={(i) => void open(i, navigate)} />}
            </For>
          </div>
        </Show>
      </Show>
    </>
  );
}
