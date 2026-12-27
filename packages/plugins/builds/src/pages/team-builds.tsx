import { api, can, useLiveQuery } from "@ever-one/plugin-sdk";
import { Button, Loaded, PageHeader, Section } from "@ever-one/ui";
import Hammer from "lucide-solid/icons/hammer";
import { createMemo, createSignal, Show } from "solid-js";
import { BuildTable, buildTopics } from "../image-builds";
import { type Build, type BuildPage, buildEnded } from "../model";
import { type ProjectSummary, projectTopics, TaskList, useClock } from "../shared";

// ── /builds ─────────────────────────────────────────────────────────────────

/** The team's image builds (spec 032), newest first, a page at a time. */
function ImageBuilds() {
  const [first, { refetch }] = useLiveQuery(() => api.get<BuildPage>("/v1/builds"), buildTopics);
  const [older, setOlder] = createSignal<Build[]>([]);
  const [next, setNext] = createSignal<string | null | undefined>(undefined);
  const [loading, setLoading] = createSignal(false);
  // A live re-read of the first page may hold a build an older page holds too: each shows once.
  const rows = () => {
    const seen = new Set<string>();
    return [...(first.error ? [] : (first()?.builds ?? [])), ...older()].filter(
      (b) => !seen.has(b.id) && seen.add(b.id),
    );
  };
  const cursor = () =>
    next() === undefined ? (first.error ? null : (first()?.next ?? null)) : next();
  const now = useClock(() => rows().some((b) => !buildEnded(b)));

  const more = async () => {
    const before = cursor();
    if (!before) return;
    setLoading(true);
    try {
      const page = await api.get<BuildPage>(`/v1/builds?before=${encodeURIComponent(before)}`);
      setOlder((held) => [...held, ...page.builds]);
      setNext(page.next);
    } finally {
      setLoading(false);
    }
  };

  return (
    <Section
      title="Image builds"
      description="Images built from the team's resources' sources. Open one for its log and images."
    >
      <Loaded resource={first} subject="image builds" onRetry={refetch}>
        {() => (
          <Show
            when={rows().length > 0}
            fallback={
              <p class="text-sm text-muted-foreground">
                No image builds yet. A resource's Build tab starts one; a deploy starts one too.
              </p>
            }
          >
            <BuildTable builds={rows()} now={now()} resource />
            <Show when={cursor()}>
              <div class="mt-3 flex justify-center">
                <Button variant="secondary" disabled={loading()} onClick={() => void more()}>
                  Older builds
                </Button>
              </div>
            </Show>
          </Show>
        )}
      </Loaded>
    </Section>
  );
}

export default function TeamBuilds() {
  // Tasks carry the project's id; the project list names it (and is optional: without
  // `projects:read` the column shows the id).
  const [projects] = useLiveQuery(
    () => api.get<{ projects: ProjectSummary[] }>("/v1/projects"),
    projectTopics,
  );
  const byId = createMemo(
    () => new Map((projects.error ? [] : (projects()?.projects ?? [])).map((p) => [p.id, p])),
  );
  return (
    <>
      <PageHeader
        docs="platform/deployments"
        title="Builds"
        description="Builds and plugin changes across the team's projects, newest first. States update live."
        icon={<Hammer class="h-4 w-4" />}
      />
      <Show when={can("builds:read")}>
        <div class="mb-6">
          <ImageBuilds />
        </div>
      </Show>
      <TaskList projects={byId()} />
    </>
  );
}
