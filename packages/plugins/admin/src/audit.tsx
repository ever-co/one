import { api } from "@ever-one/plugin-sdk";
import {
  Button,
  EmptyState,
  formatDateTime,
  Input,
  Loaded,
  LoadMore,
  Table,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import { createEffect, createResource, createSignal, For, on, Show } from "solid-js";
import {
  type AuditEntry,
  type AuditFilter,
  actorLabel,
  auditPath,
  dataSummary,
  nextBefore,
} from "./model";
import { guarded, type TabProps } from "./shared";

/** The audit log across workspaces, newest first, a keyset page (`before`) at a time. */
export function AuditTab(props: TabProps) {
  const guard = guarded(props.stepUp);
  const [workspace, setWorkspace] = createSignal("");
  const [action, setAction] = createSignal("");
  const [filter, setFilter] = createSignal<AuditFilter>({ workspace: "", action: "" });
  const [first, { refetch }] = createResource(filter, (f) =>
    guard(api.get<AuditEntry[]>(auditPath(f))),
  );
  const [older, setOlder] = createSignal<AuditEntry[]>([]);
  const [cursor, setCursor] = createSignal<string | null>(null);
  const [loadingMore, setLoadingMore] = createSignal(false);

  // A new first page starts the list over.
  createEffect(
    on(
      () => (first.error ? undefined : first()),
      (page) => {
        setOlder([]);
        setCursor(page ? nextBefore(page) : null);
      },
    ),
  );

  const feed = {
    hasMore: () => cursor() !== null,
    loadingMore,
    loadMore: async () => {
      const before = cursor();
      if (!before) return;
      setLoadingMore(true);
      try {
        const page = await guard(api.get<AuditEntry[]>(auditPath(filter(), before)));
        setOlder((list) => [...list, ...page]);
        setCursor(nextBefore(page));
      } finally {
        setLoadingMore(false);
      }
    },
  };

  return (
    <>
      <search>
        <form
          class="mb-4 flex flex-wrap items-center gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            setFilter({ workspace: workspace(), action: action() });
          }}
        >
          <Input
            class="max-w-56"
            aria-label="Workspace id"
            placeholder="Workspace id"
            value={workspace()}
            onInput={(e) => setWorkspace(e.currentTarget.value)}
          />
          <Input
            class="max-w-56"
            aria-label="Action starts with"
            placeholder="Action starts with (member.)"
            value={action()}
            onInput={(e) => setAction(e.currentTarget.value)}
          />
          <Button type="submit" variant="secondary">
            Filter
          </Button>
        </form>
      </search>
      <Loaded resource={first} subject="the audit log" onRetry={refetch}>
        {(page) => (
          <Show
            when={page().length > 0}
            fallback={<EmptyState title="No entries" description="Nothing matches this filter." />}
          >
            <Table>
              <THead>
                <tr>
                  <Th>When</Th>
                  <Th>Action</Th>
                  <Th>Actor</Th>
                  <Th>Workspace</Th>
                  <Th>Target</Th>
                  <Th>Details</Th>
                </tr>
              </THead>
              <tbody>
                <For each={[...page(), ...older()]}>
                  {(entry) => (
                    <Tr>
                      <Td class="whitespace-nowrap text-muted-foreground">
                        {formatDateTime(entry.at)}
                      </Td>
                      <Td class="font-mono">{entry.action}</Td>
                      <Td class="font-mono text-[11px]">{actorLabel(entry.actor)}</Td>
                      <Td class="font-mono text-[11px] text-muted-foreground">
                        {entry.workspace_id ?? "—"}
                      </Td>
                      <Td class="font-mono text-[11px] text-muted-foreground">
                        {entry.target ?? "—"}
                      </Td>
                      <Td class="max-w-xs font-mono text-[11px] text-muted-foreground">
                        <span class="block truncate" title={dataSummary(entry.data, 2000)}>
                          {dataSummary(entry.data)}
                        </span>
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
            <LoadMore feed={feed} />
          </Show>
        )}
      </Loaded>
    </>
  );
}
