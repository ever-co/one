import { A, api, can, type ResourceTabProps, useLiveQuery } from "@ever-one/plugin-sdk";
import { Button, EmptyState, formatDateTime, Loaded, Table, Td, THead, Th, Tr } from "@ever-one/ui";
import Rocket from "lucide-solid/icons/rocket";
import { createSignal, For, Show } from "solid-js";
import { PromoteDialog, type ReleaseChoice, RollbackDialog } from "../dialogs";
import {
  type Deployment,
  detailHref,
  resourceDeploymentsUrl,
  StatusBadge,
  shortRelease,
  topics,
  triggerLabel,
} from "../shared";

/** The releases a rollback can go back to: each one that went ready, but the one serving now. */
export function rollbackChoices(items: Deployment[]): ReleaseChoice[] {
  const ready = items.filter((d) => d.status === "ready" && d.releaseId);
  if (ready[0]?.triggerDetail?.private_app === true) return [];
  const current = ready[0]?.releaseId;
  const seen = new Set<string>(current ? [current] : []);
  const out: ReleaseChoice[] = [];
  for (const d of ready) {
    const id = d.releaseId as string;
    if (seen.has(id) || d.triggerDetail?.private_app === true) continue;
    seen.add(id);
    out.push({
      id,
      label: `${shortRelease(id)}, ready ${formatDateTime(d.readyAt ?? d.createdAt)}`,
    });
  }
  return out;
}

/**
 * A resource's deployments (spec 031 decision 26), newest first: each one's status, release and
 * trigger, a way to its page, and the rollback and promotion of the resource.
 */
export default function ResourceDeploymentsTab(props: ResourceTabProps) {
  const [page, { refetch }] = useLiveQuery(
    () => api.get<{ items: Deployment[] }>(`${resourceDeploymentsUrl(props.resource.id)}?limit=50`),
    topics,
  );
  const [rollingBack, setRollingBack] = createSignal(false);
  const [promoting, setPromoting] = createSignal(false);
  const items = () => (page.error ? [] : (page()?.items ?? []));
  const choices = () => rollbackChoices(items());
  const live = () => {
    const current = items().find((d) => d.status === "ready" && d.releaseId);
    return current && current.triggerDetail?.private_app !== true;
  };

  return (
    <>
      <Show when={can("deployments:write")}>
        <div class="mb-3 flex flex-wrap justify-end gap-2">
          <Show when={live()}>
            <Button variant="secondary" onClick={() => setPromoting(true)}>
              Promote…
            </Button>
          </Show>
          <Show when={choices().length > 0}>
            <Button variant="secondary" onClick={() => setRollingBack(true)}>
              Roll back…
            </Button>
          </Show>
        </div>
      </Show>
      <Loaded resource={page} subject="deployments" onRetry={refetch}>
        {(p) => (
          <Show
            when={p().items.length > 0}
            fallback={
              <EmptyState
                icon={<Rocket class="h-5 w-5" />}
                title="Not deployed yet"
                description="Each deployment of this resource shows up here: what started it, its release and how it ended."
                local={`ever-one deploy ${props.resource.id}`}
                docs={{ page: "platform/deployments" }}
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Deployment</Th>
                  <Th>Status</Th>
                  <Th>Release</Th>
                  <Th>Started by</Th>
                  <Th>Created</Th>
                </tr>
              </THead>
              <tbody>
                <For each={p().items}>
                  {(d) => (
                    <Tr>
                      <Td>
                        <A
                          href={detailHref(props.project, d.id)}
                          class="font-mono text-xs font-medium hover:text-primary hover:underline"
                        >
                          {d.id}
                        </A>
                      </Td>
                      <Td>
                        <StatusBadge status={d.status} />
                      </Td>
                      <Td class="font-mono text-xs">{shortRelease(d.releaseId)}</Td>
                      <Td>{triggerLabel(d.trigger)}</Td>
                      <Td class="whitespace-nowrap tabular-nums text-muted-foreground">
                        {formatDateTime(d.createdAt)}
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
      <RollbackDialog
        open={rollingBack()}
        onClose={() => setRollingBack(false)}
        onDone={refetch}
        resource={props.resource.id}
        releases={choices()}
      />
      <Show when={live()}>
        <PromoteDialog
          open={promoting()}
          onClose={() => setPromoting(false)}
          onDone={refetch}
          resource={props.resource.id}
          project={props.project}
          from={props.resource.environment}
        />
      </Show>
    </>
  );
}
