import { api, can, problemMessage, type ServerRef, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  type Column,
  ConfirmByName,
  DataTable,
  Dialog,
  Field,
  Input,
  Loaded,
  type MenuItem,
  Section,
  Switch,
  Textarea,
  toast,
} from "@ever-one/ui";
import Plus from "lucide-solid/icons/plus";
import { createSignal, Show } from "solid-js";
import {
  type Job,
  type ServerTaskPage,
  scheduleWords,
  serverTasksPath,
  taskWords,
  validTaskName,
} from "./model";
import { jobsTopics } from "./pages";
import { JobName, JobSheet, JobStatus, jobMenu, LastRun, useJobActions } from "./shared";

// ── a server's Tasks section (spec 040 decisions 26 and 27) ───────────────────────────────────

/** Turns a server's host tasks on, after it said what that allows. */
function HostTasksOnDialog(props: {
  server: ServerRef;
  runAs: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onConfirm: () => Promise<boolean>;
}) {
  const [busy, setBusy] = createSignal(false);
  const confirm = async () => {
    setBusy(true);
    if (await props.onConfirm()) props.onOpenChange(false);
    setBusy(false);
  };
  return (
    <Dialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      title={`Turn on host tasks on ${props.server.name}?`}
      footer={
        <>
          <Button variant="ghost" onClick={() => props.onOpenChange(false)}>
            Leave them off
          </Button>
          <Button variant="destructive" loading={busy()} onClick={() => void confirm()}>
            Turn on host tasks
          </Button>
        </>
      }
    >
      <p class="text-sm text-muted-foreground">
        A host task is a script that runs on the server itself, outside any container, as{" "}
        <code>{props.runAs}</code>. It can change or remove anything that user can. Only people with
        the permission <code>jobs:host-tasks</code> can add, run or remove one, and each change is
        in the audit log.
      </p>
    </Dialog>
  );
}

/** Adds a host task: a name, a script, and a schedule or none. */
function AddHostTaskDialog(props: {
  server: ServerRef;
  runAs: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onAdded: () => void;
}) {
  const [name, setName] = createSignal("");
  const [script, setScript] = createSignal("");
  const [schedule, setSchedule] = createSignal("");
  const [tried, setTried] = createSignal(false);
  const [refused, setRefused] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const wrongName = () =>
    validTaskName(name().trim())
      ? null
      : "Start with a lower-case letter, then up to 40 lower-case letters, digits or hyphens.";
  const wrongScript = () => (script().trim() ? null : "Write the script to run.");

  const submit = async (event: Event) => {
    event.preventDefault();
    setTried(true);
    if (wrongName() || wrongScript() || busy()) return;
    setBusy(true);
    setRefused(null);
    try {
      await api.post<Job>(serverTasksPath(props.server.id), {
        name: name().trim(),
        script: script(),
        ...(schedule().trim() ? { schedule: schedule().trim() } : {}),
      });
      toast(`${name().trim()} added`, { tone: "success" });
      setName("");
      setScript("");
      setSchedule("");
      setTried(false);
      props.onOpenChange(false);
      props.onAdded();
    } catch (error) {
      setRefused(problemMessage(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      title="Add a host task"
      description={`A script that runs on ${props.server.name} itself, as ${props.runAs}, for an hour at most.`}
      footer={
        <>
          <Button variant="ghost" onClick={() => props.onOpenChange(false)}>
            Cancel
          </Button>
          <Button type="submit" form="jobs-host-task" loading={busy()}>
            Add the task
          </Button>
        </>
      }
    >
      <form
        id="jobs-host-task"
        class="space-y-4"
        novalidate
        onSubmit={(event) => void submit(event)}
      >
        <Field
          label="Name"
          for="jobs-host-task-name"
          hint="It cannot be changed later, and a removed task's name cannot be used again."
          error={tried() ? wrongName() : null}
        >
          <Input
            id="jobs-host-task-name"
            placeholder="rotate-logs"
            autocomplete="off"
            autocapitalize="off"
            spellcheck={false}
            value={name()}
            onInput={(event) => setName(event.currentTarget.value)}
          />
        </Field>
        <Field
          label="Script"
          for="jobs-host-task-script"
          hint="Run with sh -c."
          error={tried() ? wrongScript() : null}
        >
          <Textarea
            id="jobs-host-task-script"
            class="font-mono"
            rows={5}
            spellcheck={false}
            value={script()}
            onInput={(event) => setScript(event.currentTarget.value)}
          />
        </Field>
        <Field
          label="Schedule (optional)"
          for="jobs-host-task-schedule"
          hint="A cron expression in UTC, such as 0 3 * * *. Without one it runs only by hand."
        >
          <Input
            id="jobs-host-task-schedule"
            class="font-mono"
            autocomplete="off"
            spellcheck={false}
            value={schedule()}
            onInput={(event) => setSchedule(event.currentTarget.value)}
          />
        </Field>
        <Show when={refused()}>{(why) => <Alert tone="danger">{why()}</Alert>}</Show>
      </form>
    </Dialog>
  );
}

/**
 * What the platform runs on a server itself: its built-in maintenance tasks, and its host tasks
 * once somebody with `jobs:host-tasks` turned them on.
 */
export default function ServerTasks(props: { server: ServerRef }) {
  const [tasks, { refetch }] = useLiveQuery(
    () => api.get<ServerTaskPage>(serverTasksPath(props.server.id)),
    jobsTopics,
  );
  const host = () => (tasks.error ? undefined : tasks()?.host_tasks);
  const runAs = () => host()?.run_as ?? "root";
  const actions = useJobActions(() => refetch());
  const [open, setOpen] = createSignal<string | null>(null);
  const [turningOn, setTurningOn] = createSignal(false);
  const [adding, setAdding] = createSignal(false);
  const [removing, setRemoving] = createSignal<Job | null>(null);
  const [switching, setSwitching] = createSignal(false);

  /** Turns host tasks on or off; the host user they run as stays the one it is. */
  const setHostTasks = async (enabled: boolean): Promise<boolean> => {
    setSwitching(true);
    try {
      await api.post(`/v1/jobs/servers/${encodeURIComponent(props.server.id)}/host-tasks`, {
        enabled,
        run_as: runAs(),
      });
      toast(enabled ? "Host tasks are on" : "Host tasks are off", {
        description: enabled ? undefined : "None of them runs until they are on again.",
        tone: "success",
      });
      refetch();
      return true;
    } catch (error) {
      toast(`Could not turn host tasks ${enabled ? "on" : "off"}`, {
        description: problemMessage(error),
        tone: "danger",
      });
      return false;
    } finally {
      setSwitching(false);
    }
  };

  const remove = async (job: Job): Promise<boolean> => {
    try {
      await api.delete(`${serverTasksPath(props.server.id)}/${encodeURIComponent(job.name)}`);
      toast(`${job.name} removed`, { tone: "success" });
      refetch();
      return true;
    } catch (error) {
      toast(`Could not remove ${job.name}`, { description: problemMessage(error), tone: "danger" });
      return false;
    }
  };

  const menu = (job: Job): MenuItem[] => {
    const items = jobMenu(job, actions, "open", () => setOpen(job.id), host()?.enabled);
    if (job.scope === "host-task" && can("jobs:host-tasks")) {
      items.push({
        label: "Remove…",
        danger: true,
        separatorBefore: true,
        onSelect: () => setRemoving(job),
      });
    }
    return items;
  };

  const columns: Column<Job>[] = [
    {
      id: "task",
      header: "Task",
      card: "title",
      cell: (job) => <JobName job={job} onOpen={() => setOpen(job.id)} />,
    },
    {
      id: "what",
      header: "What it does",
      cell: (job) => (
        <span
          class={
            job.scope === "host-task"
              ? "line-clamp-2 max-w-md font-mono text-xs break-all"
              : undefined
          }
        >
          {taskWords(job)}
        </span>
      ),
    },
    { id: "schedule", header: "Schedule", cell: (job) => scheduleWords(job) },
    { id: "state", header: "State", cell: (job) => <JobStatus job={job} /> },
    { id: "last", header: "Last run", cell: (job) => <LastRun job={job} /> },
  ];

  return (
    <>
      <Section
        title="Tasks"
        description="What runs on this server itself: its maintenance, and its host tasks."
        actions={
          <Show when={can("jobs:host-tasks") && host()?.enabled}>
            <Button size="sm" variant="secondary" onClick={() => setAdding(true)}>
              <Plus class="h-4 w-4" /> Add a host task
            </Button>
          </Show>
        }
      >
        <Loaded resource={tasks} subject="the server's tasks" onRetry={refetch}>
          {(page) => (
            <div class="space-y-4">
              <Show
                when={page().jobs.length > 0}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    No tasks yet. The built-in ones show here once the server has reported in.
                  </p>
                }
              >
                <DataTable
                  caption="The server's tasks"
                  rows={page().jobs}
                  rowKey={(job) => job.id}
                  rowName={(job) => job.name}
                  rowMenu={menu}
                  onRowClick={(job) => setOpen(job.id)}
                  columns={columns}
                />
              </Show>
              <Show when={can("jobs:host-tasks") && page().host_tasks}>
                {(flag) => (
                  <div class="space-y-1 border-t border-border pt-4">
                    <Switch
                      label="Host tasks"
                      checked={flag().enabled}
                      disabled={switching()}
                      onChange={(on) => {
                        if (on) setTurningOn(true);
                        else void setHostTasks(false);
                      }}
                    />
                    <p class="text-xs text-muted-foreground">
                      {flag().enabled
                        ? `Scripts run on the server itself, as ${flag().run_as}.`
                        : "Off: no script runs on the server itself."}
                    </p>
                  </div>
                )}
              </Show>
            </div>
          )}
        </Loaded>
      </Section>
      <JobSheet
        id={open()}
        hostTasksOn={host()?.enabled}
        onClose={() => setOpen(null)}
        onChanged={() => refetch()}
      />
      <HostTasksOnDialog
        server={props.server}
        runAs={runAs()}
        open={turningOn()}
        onOpenChange={setTurningOn}
        onConfirm={() => setHostTasks(true)}
      />
      <AddHostTaskDialog
        server={props.server}
        runAs={runAs()}
        open={adding()}
        onOpenChange={setAdding}
        onAdded={() => refetch()}
      />
      <Show when={removing()}>
        {(job) => (
          <ConfirmByName
            open
            onOpenChange={(isOpen) => {
              if (!isOpen) setRemoving(null);
            }}
            title={`Remove ${job().name}?`}
            name={job().name}
            confirmLabel="Remove the task"
            onConfirm={() => remove(job())}
          >
            <p>
              It is taken off {props.server.name} and runs no more. Its name cannot be used for
              another task of this server.
            </p>
          </ConfirmByName>
        )}
      </Show>
    </>
  );
}
