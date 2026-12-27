import { api, me, useParams } from "@ever-one/plugin-sdk";
import { PageHeader, Switch } from "@ever-one/ui";
import ScrollText from "lucide-solid/icons/scroll-text";
import { createResource, createSignal, Show } from "solid-js";
import { FilterBar, type Filters, LogTable, type ProjectRef, useFilters } from "../shared";

function ProjectLogsView(props: { slug: string }) {
  const [filters, setFilters] = useFilters();
  const [tail, setTail] = createSignal(false);
  // The live topic is keyed by the project's internal id, not its slug.
  const [project] = createResource(() =>
    api
      .get<ProjectRef | { project: ProjectRef }>(`/v1/projects/${encodeURIComponent(props.slug)}`)
      .then((p) => ("project" in p ? p.project : p)),
  );
  const projectId = () => (project.error ? undefined : project()?.id);
  const pastWindow = () => filters().range === "custom" && Boolean(filters().until);
  const tailTopic = () => {
    const workspace = me()?.workspace.id;
    const id = projectId();
    return tail() && !pastWindow() && workspace && id ? `logs:${workspace}:${id}` : null;
  };
  const tailHint = () => {
    if (project.error) return "The live tail needs the project, which could not be loaded.";
    if (pastWindow()) return "A range with an end time is history; the tail shows new output.";
    return "New output appears on top as it arrives.";
  };

  return (
    <>
      <FilterBar filters={filters()} onChange={setFilters}>
        <div class="flex flex-wrap items-center gap-3">
          <Switch
            label="Live tail"
            checked={tail()}
            disabled={!projectId() || pastWindow()}
            onChange={setTail}
          />
          <span class="text-xs text-muted-foreground">{tailHint()}</span>
        </div>
      </FilterBar>
      {/* Keyed: a feed is one list; other filters make a new one. */}
      <Show when={JSON.stringify(filters())} keyed>
        {(key) => (
          <LogTable
            project={props.slug}
            filters={JSON.parse(key) as Filters}
            tailTopic={tailTopic()}
            onFilter={setFilters}
          />
        )}
      </Show>
    </>
  );
}

export default function ProjectLogs() {
  const params = useParams<{ projectId: string }>();
  return (
    <>
      <PageHeader
        docs="platform/observability"
        local="0 logs --follow"
        title="Logs"
        description="This project's requests, builds and runtime output. Turn on the tail to follow it live."
        icon={<ScrollText class="h-4 w-4" />}
      />
      {/* Keyed: the project lookup and the tail switch belong to one project. */}
      <Show when={params.projectId} keyed>
        {(slug) => <ProjectLogsView slug={slug} />}
      </Show>
    </>
  );
}
