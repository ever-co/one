import { can, type ResourceTabProps, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Button,
  type Column,
  DataTable,
  EmptyState,
  Loaded,
  LoadMore,
  Section,
} from "@ever-one/ui";
import Clock from "lucide-solid/icons/clock";
import SquareTerminal from "lucide-solid/icons/square-terminal";
import { createSignal, Show } from "solid-js";
import { commandText, type Job, type JobPage, mayRunIn, type Run, scheduleWords } from "./model";
import { usePages } from "./pages";
import { RunDialog } from "./run-dialog";
import {
  JobName,
  JobSheet,
  JobStatus,
  jobMenu,
  LastRun,
  ProtectedNote,
  RunList,
  useJobActions,
  useProtection,
} from "./shared";

// ── a resource's Jobs tab (spec 040 decision 30) ──────────────────────────────────────────────

/** The resource's jobs, every run of it, and a command run once. */
export default function JobsTab(props: ResourceTabProps) {
  const resource = () => encodeURIComponent(props.resource.id);
  const [search, setSearch] = useSearchParams<{ job?: string }>();
  const open = (id: string | undefined) => setSearch({ job: id });
  const jobs = usePages<Job, JobPage>(
    (before) =>
      `/v1/jobs?resource=${resource()}${before ? `&before=${encodeURIComponent(before)}` : ""}`,
    (page) => page.jobs,
  );
  const protection = useProtection(() => props.resource.environment_id);
  const [running, setRunning] = createSignal(false);
  let refetchRuns = () => {};
  const changed = (job?: Job) => {
    if (job) jobs.replace(job);
    jobs.refetch();
    refetchRuns();
  };
  const actions = useJobActions(changed);

  // A run of a job reads as the job's name; a command run once, as its command.
  const what = (run: Run) =>
    jobs.rows().find((job) => job.id === run.job_id)?.name ?? commandText(run.command);

  const columns: Column<Job>[] = [
    {
      id: "job",
      header: "Job",
      card: "title",
      cell: (job) => <JobName job={job} onOpen={() => open(job.id)} />,
    },
    { id: "schedule", header: "Schedule", cell: (job) => scheduleWords(job) },
    { id: "state", header: "State", cell: (job) => <JobStatus job={job} /> },
    { id: "last", header: "Last run", cell: (job) => <LastRun job={job} /> },
  ];

  return (
    <div class="space-y-6">
      <ProtectedNote protection={protection()} />
      <Section
        title="Jobs"
        description="What this resource runs on a schedule, or when asked."
        actions={
          <Show when={mayRunIn(can, protection())}>
            <Button size="sm" variant="secondary" onClick={() => setRunning(true)}>
              <SquareTerminal class="h-4 w-4" /> Run a command
            </Button>
          </Show>
        }
      >
        <Loaded resource={jobs.first} subject="the jobs" onRetry={jobs.refetch}>
          {() => (
            <Show
              when={jobs.rows().length > 0}
              fallback={
                <EmptyState
                  icon={<Clock class="h-5 w-5" />}
                  title="No jobs"
                  description="A job is written in the resource's spec, and shows here once a release has it."
                  docs={{ page: "platform/jobs" }}
                />
              }
            >
              <DataTable
                caption="The resource's jobs, newest first"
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
      </Section>
      <Section
        title="Runs"
        description="Each run of its jobs, and each command run once, newest first."
      >
        <RunList
          url={(before) =>
            `/v1/jobs/runs?resource=${resource()}${before ? `&before=${encodeURIComponent(before)}` : ""}`
          }
          what={what}
          empty="Nothing has run yet."
          onReady={(again) => {
            refetchRuns = again;
          }}
        />
      </Section>
      <JobSheet
        id={typeof search.job === "string" ? search.job : null}
        onClose={() => open(undefined)}
        onChanged={changed}
      />
      <RunDialog
        resource={props.resource}
        open={running()}
        onOpenChange={setRunning}
        onStarted={() => changed()}
      />
    </div>
  );
}
