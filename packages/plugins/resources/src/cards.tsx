import { A, api, useLiveQuery } from "@ever-one/plugin-sdk";
import { Figure, Loaded, StatusChip, SummaryCard } from "@ever-one/ui";
import Boxes from "lucide-solid/icons/boxes";
import { For, Show } from "solid-js";
import { environments, type Resource, resourceHref, resources, topics } from "./shared";
import { byEnvironment, countByGroup } from "./summary";

/** How many projects the team-wide counts read (one request each: the list is per project). */
const PROJECTS_READ = 25;

interface ProjectRow {
  slug: string;
  name: string;
}

type Located = Resource & { project: string };

/** Every resource of the team's first projects, each with its project's slug. */
async function teamResources(): Promise<{ items: Located[]; projects: number; capped: boolean }> {
  const { projects } = await api.get<{ projects: ProjectRow[] }>("/v1/projects");
  const read = projects.slice(0, PROJECTS_READ);
  const lists = await Promise.all(
    read.map((p) =>
      resources(p.slug, {})
        .then((list) => list.map((r) => ({ ...r, project: p.slug })))
        .catch(() => [] as Located[]),
    ),
  );
  return { items: lists.flat(), projects: projects.length, capped: projects.length > read.length };
}

/** The team's resources on the Overview: how many run, wait or need attention, and which. */
export function ResourcesOverviewCard() {
  const [data, { refetch }] = useLiveQuery(teamResources, topics);
  return (
    <SummaryCard title="Resources" icon={<Boxes class="h-4 w-4" />}>
      <Loaded resource={data} subject="resources" onRetry={refetch}>
        {(d) => {
          const counts = () => countByGroup(d().items);
          const attention = () =>
            d()
              .items.filter((r) => r.status.phase === "failed" || r.status.phase === "degraded")
              .slice(0, 3);
          return (
            <>
              <div class="grid grid-cols-3 gap-3">
                <Figure value={d().items.length} label="resources" />
                <Figure value={counts().running} label="running" />
                <Figure value={counts().waiting} label="waiting for a target" />
              </div>
              <Show
                when={attention().length > 0}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    <Show
                      when={d().items.length > 0}
                      fallback="Nothing is defined yet: add a resource in a project."
                    >
                      Nothing has failed.
                    </Show>
                  </p>
                }
              >
                <ul class="space-y-1 text-sm">
                  <For each={attention()}>
                    {(r) => (
                      <li class="flex items-center justify-between gap-2">
                        <A
                          href={resourceHref(r.project, r.environment, r.name)}
                          class="truncate font-medium hover:underline"
                        >
                          {r.project} / {r.environment} / {r.name}
                        </A>
                        <StatusChip domain="resource" state={r.status.phase} />
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
              <Show when={d().capped}>
                <p class="text-xs text-muted-foreground">
                  Counted over the first {PROJECTS_READ} of {d().projects} projects.
                </p>
              </Show>
            </>
          );
        }}
      </Loaded>
    </SummaryCard>
  );
}

/** A project's resources on its overview: each environment with its counts and a way in. */
export function ResourcesProjectCard(props: { projectId: string }) {
  const [data, { refetch }] = useLiveQuery(
    () =>
      Promise.all([environments(props.projectId), resources(props.projectId, {})]).then(
        ([envs, list]) => ({ envs, list }),
      ),
    topics,
  );
  const listHref = (env?: string) =>
    `/projects/${encodeURIComponent(props.projectId)}/resources${env ? `?env=${encodeURIComponent(env)}` : ""}`;
  return (
    <SummaryCard
      title="Resources by environment"
      icon={<Boxes class="h-4 w-4" />}
      link={
        <A href={listHref()} class="text-primary hover:underline">
          All resources
        </A>
      }
    >
      <Loaded resource={data} subject="resources" onRetry={refetch}>
        {(d) => {
          const grouped = () => byEnvironment(d().list);
          return (
            <ul class="divide-y divide-border">
              <For each={d().envs}>
                {(env) => {
                  const items = () => grouped().get(env.name) ?? [];
                  const counts = () => countByGroup(items());
                  return (
                    <li class="flex flex-wrap items-center justify-between gap-2 py-2 first:pt-0 last:pb-0">
                      <A href={listHref(env.name)} class="font-medium hover:underline">
                        {env.name}
                      </A>
                      <span class="flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground">
                        <Show when={items().length > 0} fallback={<span>no resources</span>}>
                          <span>
                            {items().length} resource{items().length === 1 ? "" : "s"}
                          </span>
                          <Show when={counts().running > 0}>
                            <StatusChip tone="success" label={`${counts().running} running`} />
                          </Show>
                          <Show when={counts().attention > 0}>
                            <StatusChip tone="danger" label={`${counts().attention} failing`} />
                          </Show>
                          <Show when={counts().waiting > 0}>
                            <StatusChip
                              tone="neutral"
                              icon="dashed"
                              label={`${counts().waiting} waiting for a target`}
                            />
                          </Show>
                        </Show>
                      </span>
                    </li>
                  );
                }}
              </For>
            </ul>
          );
        }}
      </Loaded>
    </SummaryCard>
  );
}
