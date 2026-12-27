import { api, type ResourceTabProps, useLiveQuery } from "@ever-one/plugin-sdk";
import { Button, EmptyState, Loaded, StatusChip, Table, Td, THead, Th, Tr } from "@ever-one/ui";
import Boxes from "lucide-solid/icons/boxes";
import { For, Show } from "solid-js";
import {
  healthText,
  lastExitText,
  limitsText,
  type Processes,
  replicasText,
  stateView,
} from "../processes";
import { topics } from "../shared";

const processes = (id: string) =>
  api.get<Processes>(`/v1/resources/${encodeURIComponent(id)}/processes`);

/**
 * The Processes tab (spec 026 / H05): each process as its target runs it now: replicas, restarts,
 * how it last ended, where it stands, its health and the release's limits. Read live from the
 * target, so it also answers when the target cannot be reached.
 */
export default function ProcessesTab(props: ResourceTabProps) {
  const [list, { refetch }] = useLiveQuery(() => processes(props.resource.id), topics);

  return (
    <Loaded resource={list} subject="processes" onRetry={refetch}>
      {(data) => (
        <Show
          when={data().target}
          fallback={
            <EmptyState
              icon={<Boxes class="h-5 w-5" />}
              title="Not placed"
              description="This resource has no target yet, so nothing runs. Place it on a target and deploy it to see its processes here."
              docs={{ page: "platform/deployments#servers" }}
            />
          }
        >
          {(target) => (
            <div class="space-y-3">
              <div class="flex flex-wrap items-center justify-between gap-2 text-sm text-muted-foreground">
                <span>
                  On <span class="font-medium text-foreground">{target().name}</span> (
                  {target().kind}), read live.
                </span>
                <Button size="sm" variant="ghost" onClick={() => refetch()}>
                  Refresh
                </Button>
              </div>
              <Show
                when={data().processes.length > 0}
                fallback={
                  <EmptyState
                    icon={<Boxes class="h-5 w-5" />}
                    title="Nothing runs yet"
                    description="The target runs no process of this resource. Deploy it to start one."
                    local={`ever-one resources plan ${props.resource.id}`}
                  />
                }
              >
                <Table>
                  <THead>
                    <tr>
                      <Th>Process</Th>
                      <Th>State</Th>
                      <Th>Replicas</Th>
                      <Th>Restarts</Th>
                      <Th>Last exit</Th>
                      <Th>Health</Th>
                      <Th>Limits</Th>
                    </tr>
                  </THead>
                  <tbody>
                    <For each={data().processes}>
                      {(row) => {
                        const state = stateView(row.state);
                        return (
                          <Tr>
                            <Td>
                              <div class="font-medium">{row.name}</div>
                              <Show when={!row.declared}>
                                <span class="text-xs text-muted-foreground">
                                  Not in the current release: the target still runs it
                                </span>
                              </Show>
                              <Show when={row.image}>
                                {(image) => (
                                  <div class="max-w-xs truncate font-mono text-xs text-muted-foreground">
                                    {image()}
                                  </div>
                                )}
                              </Show>
                            </Td>
                            <Td>
                              <StatusChip tone={state.tone} label={state.label} />
                            </Td>
                            <Td class="whitespace-nowrap tabular-nums">{replicasText(row)}</Td>
                            <Td class="tabular-nums">{row.restarts}</Td>
                            <Td class="whitespace-nowrap">{lastExitText(row.last_exit) ?? "—"}</Td>
                            <Td>{healthText(row)}</Td>
                            <Td class="whitespace-nowrap">{limitsText(row.limits)}</Td>
                          </Tr>
                        );
                      }}
                    </For>
                  </tbody>
                </Table>
              </Show>
            </div>
          )}
        </Show>
      )}
    </Loaded>
  );
}
