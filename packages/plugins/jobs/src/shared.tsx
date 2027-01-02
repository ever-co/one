import { api, can, idempotencyKey, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Dialog,
  formatDateTime,
  Loaded,
  LoadMore,
  type MenuItem,
  Sheet,
  StatusChip,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import { createEffect, createSignal, For, type JSX, Show } from "solid-js";
import {
  commandText,
  inZone,
  type Job,
  jobState,
  mayRunJob,
  maySuspend,
  type Protection,
  type Run,
  type RunPage,
  reasonWords,
  runDuration,
  runNowRequest,
  type Started,
  scheduleWords,
  stoppable,
  suspendRequest,
  taskWords,
  triggerWords,
} from "./model";
import { jobsTopics, usePages } from "./pages";

// ── how a job and its newest run stand ────────────────────────────────────────────────────────

export function JobStatus(props: { job: Job }) {
  const state = () => jobState(props.job);
  return <StatusChip tone={state().tone} label={state().label} icon={state().icon} />;
}

/** How a job's newest run ended, and when. */
export function LastRun(props: { job: Job }) {
  return (
    <Show
      when={props.job.last_status}
      fallback={<span class="text-muted-foreground">Never ran</span>}
    >
      {(status) => (
        <div class="flex flex-wrap items-center gap-x-2 gap-y-1">
          <StatusChip domain="run" state={status()} />
          <Show when={props.job.last_ended_at}>
            {(at) => (
              <span class="whitespace-nowrap tabular-nums text-muted-foreground">
                {formatDateTime(at())}
              </span>
            )}
          </Show>
        </div>
      )}
    </Show>
  );
}

// ── what may be run where ─────────────────────────────────────────────────────────────────────

/**
 * Whether an environment is protected. Only asked for somebody the answer matters to: who may run
 * jobs, and may not in a protected environment.
 */
export function useProtection(environment: () => string | null | undefined): () => Protection {
  const asked = () => (can("jobs:run") && !can("jobs:run-protected") ? environment() : null);
  const [found] = useLiveQuery(
    async () => {
      const id = asked();
      return id
        ? api.get<{ protected?: boolean }>(`/v1/resources/environments/${encodeURIComponent(id)}`)
        : null;
    },
    () => [],
  );
  return () => {
    const environment = found.error ? null : found();
    if (!environment) return "unknown";
    return environment.protected ? "protected" : "open";
  };
}

/** Why somebody who may run jobs may not run this one, once that is known. */
export function ProtectedNote(props: { protection: Protection }) {
  return (
    <Show when={can("jobs:run") && !can("jobs:run-protected") && props.protection === "protected"}>
      <Alert tone="info" title="This environment is protected">
        Running something here needs the permission <code>jobs:run-protected</code>, which your role
        does not have. A workspace admin can run it or change your role.
      </Alert>
    </Show>
  );
}

// ── run now, suspend, resume ──────────────────────────────────────────────────────────────────

/** Runs, suspends and resumes jobs, and says what came of it; one request at a time. */
export function useJobActions(onChanged: (job?: Job) => void) {
  const [busy, setBusy] = createSignal<string | null>(null);
  // A job's key is kept until a start is answered: pressed again after a lost answer, it finds the
  // run it started and starts no second one.
  const keys = new Map<string, string>();

  const runNow = async (job: Job) => {
    if (busy()) return;
    setBusy(job.id);
    try {
      const key = keys.get(job.id) ?? idempotencyKey();
      keys.set(job.id, key);
      const { path, body } = runNowRequest(job, key);
      const run = await api.post<Started>(path, body);
      keys.delete(job.id);
      if (run.status === "failed" || run.status === "timed_out") {
        // A server's built-in task answers with how it ended.
        toast(`${job.name} failed`, {
          description: run.error ?? run.tail ?? undefined,
          tone: "danger",
        });
      } else if (run.status === "succeeded") {
        toast(`${job.name} succeeded`, { tone: "success" });
      } else {
        toast(`${job.name} started`, { tone: "success" });
      }
      onChanged();
    } catch (error) {
      toast(`Could not run ${job.name}`, { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(null);
    }
  };

  const suspend = async (job: Job, suspended: boolean) => {
    if (busy()) return;
    setBusy(job.id);
    try {
      const { path, body } = suspendRequest(job, suspended);
      const changed = await api.post<Job>(path, body);
      toast(suspended ? `${job.name} suspended` : `${job.name} resumed`, {
        description: suspended
          ? "It starts nothing on its schedule until it is resumed."
          : "It runs again from its next occurrence.",
        tone: "success",
      });
      onChanged(changed);
    } catch (error) {
      toast(`Could not ${suspended ? "suspend" : "resume"} ${job.name}`, {
        description: problemMessage(error),
        tone: "danger",
      });
    } finally {
      setBusy(null);
    }
  };

  return { busy, runNow, suspend };
}

export type JobActions = ReturnType<typeof useJobActions>;

/** A job's row menu: open it, and what the person may do with it. */
export function jobMenu(
  job: Job,
  actions: JobActions,
  protection: Protection,
  onOpen: () => void,
  hostTasksOn?: boolean,
): MenuItem[] {
  const items: MenuItem[] = [{ label: "Open", onSelect: onOpen }];
  if (mayRunJob(can, job, protection, hostTasksOn)) {
    items.push({ label: "Run now", onSelect: () => void actions.runNow(job) });
  }
  if (maySuspend(can, job)) {
    items.push({
      label: job.suspended ? "Resume" : "Suspend",
      onSelect: () => void actions.suspend(job, !job.suspended),
    });
  }
  return items;
}

// ── runs ──────────────────────────────────────────────────────────────────────────────────────

/** Asks before it stops a run: what the command has done already stays. */
function StopDialog(props: { run: Run | null; onClose: () => void; onStopped: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const stop = async (run: Run) => {
    setBusy(true);
    try {
      await api.post<Run>(`/v1/jobs/runs/${encodeURIComponent(run.id)}/cancel`, {});
      toast("Stopping the run", {
        description: "It ends as canceled once its command is stopped.",
      });
      props.onClose();
      props.onStopped();
    } catch (error) {
      toast("Could not stop the run", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Show when={props.run}>
      {(run) => (
        <Dialog
          open
          onOpenChange={(open) => {
            if (!open) props.onClose();
          }}
          title="Stop this run?"
          description="The command is stopped where it is. What it has done already is not undone."
          footer={
            <>
              <Button variant="ghost" onClick={() => props.onClose()}>
                Keep it running
              </Button>
              <Button variant="destructive" loading={busy()} onClick={() => void stop(run())}>
                Stop the run
              </Button>
            </>
          }
        >
          <p class="font-mono text-xs break-all">{commandText(run().command)}</p>
        </Dialog>
      )}
    </Show>
  );
}

function RunItem(props: { run: Run; what?: string; onStop: () => void }) {
  const run = () => props.run;
  const facts = () => {
    const list = [triggerWords(run().trigger)];
    const at = run().started_at;
    list.push(at ? formatDateTime(at) : "not started");
    const took = runDuration(run());
    if (took) list.push(`took ${took}`);
    if (run().exit_code !== null) list.push(`exit code ${run().exit_code}`);
    if (run().attempt > 1) list.push(`attempt ${run().attempt}`);
    return list.join(" · ");
  };
  return (
    <li class="space-y-1 py-3 first:pt-0 last:pb-0">
      <div class="flex min-h-8 items-center justify-between gap-2">
        <div class="flex min-w-0 items-center gap-2">
          <StatusChip domain="run" state={run().status} class="shrink-0" />
          <Show when={props.what}>
            {(what) => (
              <span class="truncate font-mono text-xs" title={what()}>
                {what()}
              </span>
            )}
          </Show>
        </div>
        <Show when={can("jobs:run") && stoppable(run())}>
          <Button size="sm" variant="ghost" onClick={() => props.onStop()}>
            Stop
          </Button>
        </Show>
      </div>
      <p class="text-xs text-muted-foreground">{facts()}</p>
      <Show when={reasonWords(run())}>
        {(why) => <p class="text-xs break-words text-destructive">{why()}</p>}
      </Show>
      <Show when={run().tail}>
        {(tail) => (
          <details class="text-xs">
            <summary class="cursor-pointer text-muted-foreground hover:text-foreground">
              Last lines of its output
            </summary>
            <pre class="mt-2 max-h-64 overflow-auto rounded-md bg-surface-secondary p-3 font-mono break-all whitespace-pre-wrap">
              {tail()}
            </pre>
          </details>
        )}
      </Show>
    </li>
  );
}

/** Runs, newest first, a page at a time, each with the end of its output, and stopped from here. */
export function RunList(props: {
  url: (before: string | null) => string;
  /** What a run is of, where the list holds more than one job's. */
  what?: (run: Run) => string;
  empty: string;
  /** Hands the list's re-read to the page, for a run it starts. */
  onReady?: (refetch: () => void) => void;
}) {
  const runs = usePages<Run, RunPage>(
    (before) => props.url(before),
    (page) => page.runs,
  );
  props.onReady?.(runs.refetch);
  const [stopping, setStopping] = createSignal<Run | null>(null);
  return (
    <>
      <Loaded resource={runs.first} subject="the runs" onRetry={runs.refetch}>
        {() => (
          <Show
            when={runs.rows().length > 0}
            fallback={<p class="text-sm text-muted-foreground">{props.empty}</p>}
          >
            <ul class="divide-y divide-border" aria-label="Runs, newest first">
              <For each={runs.rows()}>
                {(run) => (
                  <RunItem run={run} what={props.what?.(run)} onStop={() => setStopping(run)} />
                )}
              </For>
            </ul>
            <LoadMore feed={runs.feed} />
          </Show>
        )}
      </Loaded>
      <StopDialog run={stopping()} onClose={() => setStopping(null)} onStopped={runs.refetch} />
    </>
  );
}

// ── one job ───────────────────────────────────────────────────────────────────────────────────

function Fact(props: { term: string; children: JSX.Element }) {
  return (
    <div class="flex items-start justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <dt class="shrink-0 text-muted-foreground">{props.term}</dt>
      <dd class="min-w-0 text-right break-words">{props.children}</dd>
    </div>
  );
}

/** The next occurrences in the job's zone and, where it is another one, in the viewer's. */
function Occurrences(props: { job: Job; next: string[] }) {
  const zone = () => props.job.timezone ?? "UTC";
  const mine = Intl.DateTimeFormat().resolvedOptions().timeZone;
  return (
    <Table>
      <THead>
        <tr>
          <Th>In {zone()}</Th>
          <Show when={zone() !== mine}>
            <Th>In your time zone ({mine})</Th>
          </Show>
        </tr>
      </THead>
      <tbody>
        <For each={props.next}>
          {(at) => (
            <Tr>
              <Td class="tabular-nums">{inZone(at, zone())}</Td>
              <Show when={zone() !== mine}>
                <Td class="tabular-nums">{inZone(at)}</Td>
              </Show>
            </Tr>
          )}
        </For>
      </tbody>
    </Table>
  );
}

function JobDetail(props: {
  id: string;
  hostTasksOn?: boolean;
  onName: (name: string) => void;
  onChanged: (job?: Job) => void;
}) {
  const [job, { refetch }] = useLiveQuery(
    () => api.get<Job>(`/v1/jobs/${encodeURIComponent(props.id)}`),
    jobsTopics,
  );
  createEffect(() => {
    const name = job.error ? undefined : job()?.name;
    if (name) props.onName(name);
  });
  const protection = useProtection(() => (job.error ? null : job()?.environment_id));
  const mayRun = (j: Job) => mayRunJob(can, j, protection(), props.hostTasksOn);
  let refetchRuns = () => {};
  const actions = useJobActions((changed) => {
    refetch();
    refetchRuns();
    props.onChanged(changed);
  });
  return (
    <Loaded
      resource={job}
      subject="this job"
      onRetry={refetch}
      notFound={{
        title: "This job is gone",
        description: "Its release no longer has it, or its server was removed.",
      }}
    >
      {(j) => (
        <div class="space-y-6">
          <Show when={mayRun(j()) || maySuspend(can, j())}>
            <div class="flex flex-wrap gap-2">
              <Show when={mayRun(j())}>
                <Button
                  size="sm"
                  disabled={actions.busy() !== null}
                  onClick={() => void actions.runNow(j())}
                >
                  Run now
                </Button>
              </Show>
              <Show when={maySuspend(can, j())}>
                <Button
                  size="sm"
                  variant="secondary"
                  disabled={actions.busy() !== null}
                  onClick={() => void actions.suspend(j(), !j().suspended)}
                >
                  {j().suspended ? "Resume" : "Suspend"}
                </Button>
              </Show>
            </div>
          </Show>
          <Show when={j().environment_id}>
            <ProtectedNote protection={protection()} />
          </Show>
          <dl>
            <Fact term="State">
              <JobStatus job={j()} />
            </Fact>
            <Fact term="Schedule">{scheduleWords(j())}</Fact>
            <Show
              when={taskWords(j())}
              fallback={
                <Fact term="Command">
                  <code class="text-xs break-all">{commandText(j().command)}</code>
                </Fact>
              }
            >
              {(words) => <Fact term="What it does">{words()}</Fact>}
            </Show>
            <Show when={j().process}>{(process) => <Fact term="Process">{process()}</Fact>}</Show>
            <Show when={j().max_consecutive_failures > 0}>
              <Fact term="Suspended after">{j().max_consecutive_failures} failures in a row</Fact>
            </Show>
          </dl>
          <Show when={(j().next ?? []).length > 0}>
            <section>
              <h3 class="mb-2 text-sm font-medium">Next occurrences</h3>
              <Occurrences job={j()} next={j().next ?? []} />
            </section>
          </Show>
          <section>
            <h3 class="mb-2 text-sm font-medium">Runs</h3>
            <RunList
              url={(before) =>
                `/v1/jobs/${encodeURIComponent(props.id)}/runs${before ? `?before=${encodeURIComponent(before)}` : ""}`
              }
              empty="No runs yet. One is listed here when it starts, on its schedule or by hand."
              onReady={(again) => {
                refetchRuns = again;
              }}
            />
          </section>
        </div>
      )}
    </Loaded>
  );
}

/** A job in a panel beside its list: how it stands, its next occurrences, its runs, its actions. */
export function JobSheet(props: {
  id: string | null;
  /** Whether its server's host tasks are on, where the page knows. */
  hostTasksOn?: boolean;
  onClose: () => void;
  onChanged: (job?: Job) => void;
}) {
  const [named, setNamed] = createSignal<{ id: string; name: string }>();
  // Until the job is read its name is not known, and the one opened before it is another job.
  const title = () => {
    const known = named();
    return known && known.id === props.id ? known.name : "Job";
  };
  return (
    <Sheet
      open={props.id !== null}
      onOpenChange={(open) => {
        if (!open) props.onClose();
      }}
      title={title()}
    >
      <Show when={props.id} keyed>
        {(id) => (
          <JobDetail
            id={id}
            hostTasksOn={props.hostTasksOn}
            onName={(name) => setNamed({ id, name })}
            onChanged={props.onChanged}
          />
        )}
      </Show>
    </Sheet>
  );
}

// ── the button that opens a job ───────────────────────────────────────────────────────────────

/** A job's name in a list: the button that opens it, for the keyboard too (`data-row-opener`). */
export function JobName(props: { job: Job; onOpen: () => void }) {
  return (
    <button
      type="button"
      data-row-opener
      class="rounded text-left font-medium hover:underline focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none"
      onClick={() => props.onOpen()}
    >
      {props.job.name}
    </button>
  );
}
