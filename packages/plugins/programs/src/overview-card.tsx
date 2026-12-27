import { A, api, me, useLiveQuery } from "@ever-one/plugin-sdk";
import { ended, kindLabel, type ProgramView, topicFor } from "@ever-one/programs";
import { Figure, formatDateTime, Loaded, StatusChip, SummaryCard } from "@ever-one/ui";
import Workflow from "lucide-solid/icons/workflow";
import { For, Show } from "solid-js";

/** The team's operations on the Overview: what runs or waits now, and the last that failed. */
export default function OperationsCard() {
  const [data, { refetch }] = useLiveQuery(
    () => api.get<ProgramView[]>("/v1/programs?limit=50"),
    () => {
      const workspace = me()?.workspace?.id;
      return workspace ? [topicFor(workspace)] : [];
    },
  );
  return (
    <SummaryCard
      title="Operations"
      icon={<Workflow class="h-4 w-4" />}
      link={
        <A href="/operations" class="text-primary hover:underline">
          All operations
        </A>
      }
    >
      <Loaded resource={data} subject="operations" onRetry={refetch}>
        {(list) => {
          const running = () => list().filter((p) => p.status === "running").length;
          const waiting = () => list().filter((p) => p.status === "waiting").length;
          const failed = () => list().filter((p) => p.status === "failed");
          const latest = () =>
            list()
              .filter((p) => ended(p.status))
              .slice(0, 3);
          return (
            <>
              <div class="grid grid-cols-3 gap-3">
                <Figure value={running()} label="running" />
                <Figure value={waiting()} label="waiting" />
                <Figure value={failed().length} label="failed lately" />
              </div>
              <Show
                when={latest().length > 0}
                fallback={<p class="text-sm text-muted-foreground">Nothing has finished yet.</p>}
              >
                <ul class="space-y-1 text-sm">
                  <For each={latest()}>
                    {(p) => (
                      <li class="flex items-center justify-between gap-2">
                        <A href={`/operations/${p.id}`} class="truncate hover:underline">
                          <span class="font-medium">{kindLabel(p.kind)}</span>
                          <span class="ml-2 text-xs text-muted-foreground">
                            {formatDateTime(p.ended_at ?? p.updated_at)}
                          </span>
                        </A>
                        <StatusChip domain="program" state={p.status} />
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </>
          );
        }}
      </Loaded>
    </SummaryCard>
  );
}
