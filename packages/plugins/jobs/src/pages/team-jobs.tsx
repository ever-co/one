import { A, can, useSearchParams } from "@ever-one/plugin-sdk";
import {
  type Column,
  DataTable,
  DensityToggle,
  EmptyState,
  Field,
  Loaded,
  LoadMore,
  NativeSelect,
  PageHeader,
} from "@ever-one/ui";
import Clock from "lucide-solid/icons/clock";
import { For, Show } from "solid-js";
import { isServerTask, type Job, type JobPage, STATE_FILTERS, scheduleWords } from "../model";
import { usePages } from "../pages";
import { JobName, JobSheet, JobStatus, jobMenu, LastRun, useJobActions } from "../shared";

// ── /jobs ─────────────────────────────────────────────────────────────────────────────────────

/** What a job belongs to: a link to its resource, or the server it runs on. */
function Owner(props: { job: Job }) {
  return (
    <Show
      when={isServerTask(props.job)}
      fallback={
        <A
          href={`/r/${encodeURIComponent(props.job.resource_id)}/jobs`}
          class="font-mono text-primary hover:underline"
        >
          {props.job.resource_id}
        </A>
      }
    >
      {props.job.scope === "host-task" ? "Host task of " : "Server task of "}
      <span class="font-mono">{props.job.resource_id}</span>
    </Show>
  );
}

/** Every job of the workspace's resources and servers, newest first, filtered in the address. */
export default function TeamJobs() {
  const [search, setSearch] = useSearchParams<{ state?: string; job?: string }>();
  const filter = () => STATE_FILTERS.find((f) => f.value === search.state) ?? STATE_FILTERS[0];
  const open = (id: string | undefined) => setSearch({ job: id });
  const jobs = usePages<Job, JobPage>(
    (before) => {
      const params = new URLSearchParams();
      if (filter().value) params.set("state", filter().value);
      if (before) params.set("before", before);
      const query = params.toString();
      return `/v1/jobs${query ? `?${query}` : ""}`;
    },
    (page) => page.jobs,
  );
  const changed = (job?: Job) => {
    if (job) jobs.replace(job);
    jobs.refetch();
  };
  const actions = useJobActions(changed);
  // The jobs are of many environments: whoever may not run in a protected one runs a job from its
  // panel, which looks up the job's own.
  const protection = () => (can("jobs:run-protected") ? "open" : "unknown");

  const columns: Column<Job>[] = [
    {
      id: "job",
      header: "Job",
      card: "title",
      cell: (job) => <JobName job={job} onOpen={() => open(job.id)} />,
    },
    { id: "owner", header: "Belongs to", cell: (job) => <Owner job={job} /> },
    { id: "schedule", header: "Schedule", cell: (job) => scheduleWords(job) },
    { id: "state", header: "State", cell: (job) => <JobStatus job={job} /> },
    { id: "last", header: "Last run", cell: (job) => <LastRun job={job} /> },
  ];

  return (
    <>
      <PageHeader
        docs="platform/jobs"
        local="ever-one jobs list"
        title="Jobs"
        description="The scheduled jobs of the team's resources and the tasks of its servers, and how each last ran."
        icon={<Clock class="h-4 w-4" />}
        actions={<DensityToggle />}
      />
      <div class="mb-4 max-w-xs">
        <Field label="Show" for="jobs-state">
          <NativeSelect
            id="jobs-state"
            value={filter().value}
            onChange={(event) => setSearch({ state: event.currentTarget.value || undefined })}
          >
            <For each={STATE_FILTERS}>{(f) => <option value={f.value}>{f.label}</option>}</For>
          </NativeSelect>
        </Field>
      </div>
      <Loaded resource={jobs.first} subject="the jobs" onRetry={jobs.refetch}>
        {() => (
          <Show
            when={jobs.rows().length > 0}
            fallback={
              <EmptyState
                icon={<Clock class="h-5 w-5" />}
                title={filter().none}
                description={
                  filter().value
                    ? undefined
                    : "A job is written in a resource's spec and shows here once a release has it. A server's tasks show once it has reported in."
                }
                docs={filter().value ? undefined : { page: "platform/jobs" }}
              />
            }
          >
            <DataTable
              caption="Jobs, newest first"
              rows={jobs.rows()}
              rowKey={(job) => job.id}
              rowName={(job) => job.name}
              rowMenu={(job) => jobMenu(job, actions, protection(), () => open(job.id))}
              onRowClick={(job) => open(job.id)}
              columns={columns}
            />
            <LoadMore feed={jobs.feed} />
          </Show>
        )}
      </Loaded>
      <JobSheet
        id={typeof search.job === "string" ? search.job : null}
        onClose={() => open(undefined)}
        onChanged={changed}
      />
    </>
  );
}
