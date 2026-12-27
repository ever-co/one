import { A, api, me, useLiveQuery } from "@ever-one/plugin-sdk";
import { EmptyState, PageHeader, Spinner } from "@ever-one/ui";
import SquareTerminal from "lucide-solid/icons/square-terminal";
import { For, Show } from "solid-js";

interface ProjectSummary {
  slug: string;
  name: string;
  status: string;
}

const topics = () => (me() ? [`projects:${me()?.workspace.id}`] : []);

/** `/console` — pick a project. */
export default function ConsoleIndex() {
  const [projects] = useLiveQuery(
    () => api.get<{ projects: ProjectSummary[] }>("/v1/projects"),
    topics,
  );
  return (
    <>
      <PageHeader
        title="Console"
        description="The 0 agent in your project's repository, live in the browser. What it teaches is pushed back as you."
        icon={<SquareTerminal class="h-4 w-4" />}
      />
      <Show when={projects()} fallback={<Spinner />}>
        <Show
          when={(projects()?.projects ?? []).length > 0}
          fallback={
            <EmptyState
              title="No projects yet"
              description="Create a project to open a console in it."
            />
          }
        >
          <div class="grid gap-3 sm:grid-cols-2 xl:grid-cols-3">
            <For each={projects()?.projects}>
              {(p) => (
                <A
                  href={`/console/${encodeURIComponent(p.slug)}`}
                  class="flex items-center justify-between rounded-lg border border-border bg-card px-4 py-3 hover:border-border-strong"
                >
                  <span class="font-medium">{p.name}</span>
                  <span class="text-xs text-muted-foreground">Open console →</span>
                </A>
              )}
            </For>
          </div>
        </Show>
      </Show>
    </>
  );
}
