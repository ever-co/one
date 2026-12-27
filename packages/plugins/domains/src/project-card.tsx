import { A, api, useLiveQuery } from "@ever-one/plugin-sdk";
import { Loaded, SummaryCard } from "@ever-one/ui";
import Globe from "lucide-solid/icons/globe";
import { For, Show } from "solid-js";
import { type Domain, StatusBadge, topics } from "./shared";

/** A project's domains on its overview: each with whether it is verified. */
export default function DomainsProjectCard(props: { projectId: string }) {
  const [list, { refetch }] = useLiveQuery(
    () => api.get<Domain[]>(`/v1/domains/project/${encodeURIComponent(props.projectId)}`),
    topics,
  );
  const href = () => `/projects/${encodeURIComponent(props.projectId)}/domains`;
  return (
    <SummaryCard
      title="Domains"
      icon={<Globe class="h-4 w-4" />}
      link={
        <A href={href()} class="text-primary hover:underline">
          Manage
        </A>
      }
    >
      <Loaded resource={list} subject="domains" onRetry={refetch}>
        {(domains) => (
          <Show
            when={domains().length > 0}
            fallback={
              <p class="text-sm text-muted-foreground">
                No custom domain.{" "}
                <A href={href()} class="text-primary hover:underline">
                  Add one
                </A>
              </p>
            }
          >
            <ul class="space-y-1 text-sm">
              <For each={domains().slice(0, 4)}>
                {(d) => (
                  <li class="flex items-center justify-between gap-2">
                    <span class="truncate font-medium">{d.name}</span>
                    <StatusBadge status={d.status} />
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
    </SummaryCard>
  );
}
