import { A, api, me, useLiveQuery, useNavigate, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  buttonVariants,
  type Column,
  copyText,
  DataTable,
  DensityToggle,
  EmptyState,
  FilterChips,
  formatDateTime,
  Loaded,
  type MenuItem,
  parseSort,
  Sheet,
  StatusChip,
  sortParam,
  statusView,
  toast,
} from "@ever-one/ui";
import Hammer from "lucide-solid/icons/hammer";
import ScrollText from "lucide-solid/icons/scroll-text";
import { type Accessor, createEffect, createSignal, type JSX, onCleanup, Show } from "solid-js";
import {
  buildLogsHref,
  durationMs,
  exitText,
  formatDuration,
  purposeLabel,
  type Task,
  unfinished,
} from "./model";

// ── helpers ─────────────────────────────────────────────────────────────────

export const topics = () => (me() ? [`tasks:${me()?.workspace.id}`] : []);
export const projectTopics = () => (me() ? [`projects:${me()?.workspace.id}`] : []);

export interface ProjectSummary {
  id: string;
  slug: string;
  name: string;
}

export const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

/** A task's state in the console's one status vocabulary. */
export function StateBadge(props: { state: string }) {
  return <StatusChip domain="build" state={props.state} />;
}

/** The current time, ticking every second while `active()` (a task is still running). */
export function useClock(active: Accessor<boolean>): Accessor<number> {
  const [now, setNow] = createSignal(Date.now());
  createEffect(() => {
    if (!active()) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    onCleanup(() => clearInterval(timer));
  });
  return now;
}

function Duration(props: { task: Task; now: number }) {
  const text = () => formatDuration(durationMs(props.task, props.now));
  return (
    <span class="tabular-nums">
      {text()}
      <Show when={unfinished(props.task)}>
        <span class="text-muted-foreground"> so far</span>
      </Show>
    </span>
  );
}

function ExitCode(props: { code: number | null }) {
  return (
    <code class={props.code !== null && props.code !== 0 ? "text-destructive" : undefined}>
      {exitText(props.code)}
    </code>
  );
}

// ── the detail drawer ───────────────────────────────────────────────────────

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <div class="flex items-center justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <span class="text-muted-foreground">{props.label}</span>
      <span class="min-w-0 truncate text-right font-medium">{props.children}</span>
    </div>
  );
}

function TaskSheet(props: {
  id: string;
  slugOf: (task: Task) => string | undefined;
  onClose: () => void;
}) {
  const [task, { refetch }] = useLiveQuery(
    () => api.get<Task>(`/v1/tasks/${encodeURIComponent(props.id)}`),
    topics,
  );
  const loaded = () => (task.error ? undefined : task());
  const now = useClock(() => Boolean(loaded() && unfinished(loaded() as Task)));
  const slug = () => {
    const t = loaded();
    return t ? props.slugOf(t) : undefined;
  };
  return (
    <Sheet
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={loaded() ? purposeLabel(loaded()?.purpose) : "Task"}
      description={props.id}
      footer={
        <Show when={slug()}>
          {(s) => (
            <A href={buildLogsHref(s())} class={buttonVariants({ variant: "secondary" })}>
              <ScrollText class="h-4 w-4" /> Open build logs
            </A>
          )}
        </Show>
      }
    >
      <Loaded
        resource={task}
        subject="tasks"
        onRetry={refetch}
        notFound={{
          title: "Task not found",
          description: "It may belong to another team, or the link is wrong.",
        }}
      >
        {(t) => (
          <div class="space-y-6">
            <div>
              <Row label="State">
                <StateBadge state={t().state} />
              </Row>
              <Row label="Purpose">{purposeLabel(t().purpose)}</Row>
              <Row label="Runner">{t().runner || "—"}</Row>
              <Row label="Exit code">
                <ExitCode code={t().exit_code} />
              </Row>
              <Row label="Duration">
                <Duration task={t()} now={now()} />
              </Row>
              <Row label="Started">{formatDateTime(t().created_at)}</Row>
              <Row label="Ended">{formatDateTime(t().ended_at)}</Row>
            </div>
            <Show when={t().command}>
              <div>
                <p class="mb-1 text-xs font-medium text-muted-foreground">Command</p>
                <pre class="overflow-x-auto rounded-lg bg-surface-secondary p-3 font-mono text-xs whitespace-pre-wrap break-all">
                  {t().command}
                </pre>
              </div>
            </Show>
            <Show when={t().error}>
              <Alert tone="danger" title="Error">
                <p class="mt-1 whitespace-pre-wrap break-words">{t().error}</p>
              </Alert>
            </Show>
            <div>
              <p class="mb-1 text-xs font-medium text-muted-foreground">Output</p>
              <Show
                when={t().output_tail}
                fallback={
                  <p class="rounded-lg border border-dashed border-border px-3 py-4 text-sm text-muted-foreground">
                    {unfinished(t())
                      ? "The output's last lines show here when the task ends."
                      : "No output was kept. Build output is kept only when this installation retains log bodies; the logs may still have it."}
                  </p>
                }
              >
                <pre class="max-h-[50vh] overflow-auto rounded-lg bg-surface-secondary p-3 font-mono text-xs leading-relaxed whitespace-pre-wrap break-all">
                  {t().output_tail}
                </pre>
              </Show>
            </div>
          </div>
        )}
      </Loaded>
    </Sheet>
  );
}

// ── the list ────────────────────────────────────────────────────────────────

/** A project's tasks (or the team's, with a project column), newest first; `?task=` opens one. */
export function TaskList(props: { project?: string; projects?: Map<string, ProjectSummary> }) {
  const [search, setSearch] = useSearchParams();
  const [tasks, { refetch }] = useLiveQuery(
    () =>
      api.get<Task[]>(
        props.project ? `/v1/tasks?project=${encodeURIComponent(props.project)}` : "/v1/tasks",
      ),
    topics,
  );
  const list = () => (tasks.error ? [] : (tasks() ?? []));
  const now = useClock(() => list().some(unfinished));
  const openId = () => (typeof search.task === "string" && search.task ? search.task : null);
  const open = (id: string) => setSearch({ task: id });
  const projectOf = (task: Task) =>
    task.project_id ? props.projects?.get(task.project_id) : undefined;
  const slugOf = (task: Task) => props.project ?? projectOf(task)?.slug;
  const navigate = useNavigate();
  const sort = () => parseSort(typeof search.sort === "string" ? search.sort : null);
  const state = () => (typeof search.state === "string" ? search.state : "");
  const stateLabel = (value: string) => statusView("build", value).label;

  const menu = (task: Task): MenuItem[] => {
    const items: MenuItem[] = [
      { label: "Open", onSelect: () => open(task.id) },
      {
        label: "Copy its id",
        onSelect: () => {
          void copyText(task.id).then((ok) =>
            ok
              ? toast("Copied", { description: task.id })
              : toast("Could not copy", { description: task.id, tone: "danger" }),
          );
        },
      },
    ];
    const slug = slugOf(task);
    if (slug) items.push({ label: "Build logs", onSelect: () => navigate(buildLogsHref(slug)) });
    if (state() !== task.state) {
      items.push({
        label: `Only ${stateLabel(task.state).toLowerCase()}`,
        onSelect: () => setSearch({ state: task.state }),
      });
    }
    return items;
  };

  const columns = (): Column<Task>[] => [
    {
      id: "task",
      header: "Task",
      card: "title",
      sortBy: (task) => purposeLabel(task.purpose),
      cell: (task) => (
        <button
          type="button"
          data-row-opener
          class="font-medium hover:text-primary hover:underline"
          onClick={() => open(task.id)}
        >
          {purposeLabel(task.purpose)}
        </button>
      ),
    },
    ...(props.project
      ? []
      : [
          {
            id: "project",
            header: "Project",
            sortBy: (task: Task) => projectOf(task)?.name ?? task.project_id ?? "",
            cell: (task: Task) => (
              <Show
                when={projectOf(task)}
                fallback={<code class="text-muted-foreground">{task.project_id ?? "—"}</code>}
              >
                {(p) => (
                  <A
                    href={`/projects/${encodeURIComponent(p().slug)}/builds`}
                    class="hover:text-primary hover:underline"
                  >
                    {p().name}
                  </A>
                )}
              </Show>
            ),
          },
        ]),
    {
      id: "state",
      header: "State",
      sortBy: (task) => stateLabel(task.state),
      cell: (task) => <StateBadge state={task.state} />,
    },
    {
      id: "runner",
      header: "Runner",
      class: "text-muted-foreground",
      sortBy: (task) => task.runner ?? "",
      cell: (task) => task.runner || "—",
    },
    {
      id: "duration",
      header: "Duration",
      sortBy: (task) => durationMs(task, now()),
      cell: (task) => <Duration task={task} now={now()} />,
    },
    {
      id: "exit",
      header: "Exit",
      sortBy: (task) => (typeof task.exit_code === "number" ? task.exit_code : null),
      cell: (task) => <ExitCode code={task.exit_code} />,
    },
    {
      id: "started",
      header: "Started",
      align: "right",
      class: "text-muted-foreground",
      sortBy: (task) => Date.parse(task.created_at),
      sortFirst: "desc",
      cell: (task) => formatDateTime(task.created_at),
    },
  ];

  return (
    <>
      <Loaded
        resource={tasks}
        subject="builds"
        onRetry={refetch}
        notFound={props.project ? PROJECT_NOT_FOUND : undefined}
      >
        {(rows) => (
          <Show
            when={rows().length > 0}
            fallback={
              <EmptyState
                icon={<Hammer class="h-5 w-5" />}
                title="No builds yet"
                description={
                  props.project
                    ? "Builds and framework plugin changes for this project run as tasks on a runner, and show up here."
                    : "Builds and framework plugin changes run as tasks on a runner, and show up here as they start."
                }
                action={
                  <A
                    href={props.project ? `/projects/${props.project}/deployments` : "/"}
                    class={buttonVariants()}
                  >
                    {props.project ? "Deploy this project" : "Open projects"}
                  </A>
                }
                docs={{ page: "platform/deployments" }}
              />
            }
          >
            <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
              <FilterChips
                chips={state() ? [{ id: "state", label: `State: ${stateLabel(state())}` }] : []}
                onRemove={() => setSearch({ state: undefined })}
              />
              <DensityToggle class="ml-auto" />
            </div>
            <Show
              when={rows().some((task) => !state() || task.state === state())}
              fallback={
                <EmptyState
                  icon={<Hammer class="h-5 w-5" />}
                  title="No builds match"
                  description={`None of the 50 newest tasks is ${stateLabel(state()).toLowerCase()}.`}
                  action={
                    <Button variant="secondary" onClick={() => setSearch({ state: undefined })}>
                      Clear the filter
                    </Button>
                  }
                />
              }
            >
              <DataTable
                rows={rows().filter((task) => !state() || task.state === state())}
                columns={columns()}
                caption="Build tasks, newest first"
                sort={sort()}
                onSortChange={(next) => setSearch({ sort: sortParam(next) })}
                onRowClick={(task) => open(task.id)}
                rowName={(task) => `${purposeLabel(task.purpose)} ${task.id}`}
                rowMenu={menu}
              />
            </Show>
            <p class="mt-3 text-xs text-muted-foreground">
              The 50 newest tasks. States update live.
            </p>
          </Show>
        )}
      </Loaded>
      {/* Keyed: one drawer per task, so its query and clock belong to it. */}
      <Show when={openId()} keyed>
        {(id) => (
          <TaskSheet id={id} slugOf={slugOf} onClose={() => setSearch({ task: undefined })} />
        )}
      </Show>
    </>
  );
}
