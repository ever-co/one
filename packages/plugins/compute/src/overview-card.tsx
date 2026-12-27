import { A, api, useLiveQuery } from "@ever-one/plugin-sdk";
import { Figure, Loaded, StatusChip, SummaryCard } from "@ever-one/ui";
import Server from "lucide-solid/icons/server";
import { Show } from "solid-js";
import type { Server as ServerRow } from "./model";
import { topics } from "./shared";

/** A target work can be placed on (`GET /v1/compute/targets`). */
interface Target {
  id: string;
  health?: string;
}

/** The team's infrastructure on the Overview: servers and where work can be placed. */
export default function ServersCard() {
  const [data, { refetch }] = useLiveQuery(
    () =>
      Promise.all([
        api.get<ServerRow[]>("/v1/compute/servers"),
        api.get<Target[]>("/v1/compute/targets").catch(() => [] as Target[]),
      ]).then(([servers, targets]) => ({ servers, targets })),
    topics,
  );
  return (
    <SummaryCard
      title="Infrastructure"
      icon={<Server class="h-4 w-4" />}
      link={
        <A href="/infrastructure/servers" class="text-primary hover:underline">
          Servers
        </A>
      }
    >
      <Loaded resource={data} subject="servers" onRetry={refetch}>
        {(d) => {
          const online = () => d().servers.filter((s) => s.status === "online").length;
          const healthy = () => d().targets.filter((t) => t.health === "healthy").length;
          return (
            <>
              <div class="grid grid-cols-3 gap-3">
                <Figure value={d().servers.length} label="servers" />
                <Figure value={online()} label="online" />
                <Figure value={d().targets.length} label="targets" />
              </div>
              <Show
                when={d().targets.length > 0}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    Nothing to run resources on yet. Attach a server: until then new resources wait
                    for a target.
                  </p>
                }
              >
                <p class="flex items-center gap-2 text-sm text-muted-foreground">
                  <StatusChip
                    tone={healthy() === d().targets.length ? "success" : "warning"}
                    label={`${healthy()} of ${d().targets.length} healthy`}
                  />
                </p>
              </Show>
            </>
          );
        }}
      </Loaded>
    </SummaryCard>
  );
}
