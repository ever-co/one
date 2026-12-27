import { A, api, can, useLiveQuery } from "@ever-one/plugin-sdk";
import { Figure, Loaded, SummaryCard } from "@ever-one/ui";
import LayoutGrid from "lucide-solid/icons/layout-grid";
import { For, Show } from "solid-js";
import { isAppProject, type Listing, topics } from "./shared";

/** The team's projects on the Overview: how many of each kind, and the ones changed last. */
export default function ProjectsCard() {
  const [data, { refetch }] = useLiveQuery(() => api.get<Listing>("/v1/projects"), topics);
  return (
    <SummaryCard
      title="Projects"
      icon={<LayoutGrid class="h-4 w-4" />}
      link={
        <A href="/" class="text-primary hover:underline">
          All projects
        </A>
      }
    >
      <Loaded resource={data} subject="projects" onRetry={refetch}>
        {(d) => {
          const apps = () => d().projects.filter(isAppProject).length;
          const recent = () =>
            [...d().projects].sort((a, b) => b.updated_at.localeCompare(a.updated_at)).slice(0, 3);
          return (
            <>
              <div class="grid grid-cols-3 gap-3">
                <Figure value={d().projects.length} label="projects" />
                <Figure value={apps()} label="app projects" />
                <Figure value={d().projects.length - apps()} label="Zero sites" />
              </div>
              <Show
                when={recent().length > 0}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    No project yet.{" "}
                    <Show when={can("projects:create")}>
                      <A href="/projects/new" class="text-primary hover:underline">
                        Create the first one
                      </A>
                    </Show>
                  </p>
                }
              >
                <ul class="space-y-1 text-sm">
                  <For each={recent()}>
                    {(p) => (
                      <li class="flex items-center justify-between gap-2">
                        <A
                          href={`/projects/${encodeURIComponent(p.slug)}`}
                          class="truncate font-medium hover:underline"
                        >
                          {p.name}
                        </A>
                        <span class="shrink-0 text-xs text-muted-foreground">
                          {isAppProject(p) ? "App project" : "Zero site"}
                        </span>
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
