# Jobs

How Ever One runs a command in a resource's image and configuration. This page describes what
exists today: **one-off runs** and their history; **scheduled jobs on a server**, which the
server's agent fires and One keeps the history of, watches for occurrences nobody reported,
suspends after failures in a row, and tells people about; **a server's tasks**; and where all of
it is [in the console](#in-the-console). Spec 040 still adds Kubernetes and interactive runs.

## A one-off run

A run executes one command once, in one of a resource's processes as its current release has
it: the same image, variables, secrets, files and volumes, on the target the resource is placed
on. It never restarts, opens no port and has no health check. It ends with the command's exit
code and keeps the last lines of its output (at most 20 lines and 4 KiB, as the target's
redaction left them).

```sh
ever-one run res_01J… -- ./manage.py migrate
ever-one run res_01J… --process worker --timeout 600 -- bin/report --yesterday
ever-one run res_01J… --detach -- bin/reindex   # prints the run's id and returns
```

`ever-one run` waits for the run, prints its output's tail, and exits with the command's exit
code. When the run ended without one (canceled, timed out, never started), it exits with 1 and
says why. `--process` picks the process; without it, the run uses the workload's first process,
or for an `app` with no process list, the one named after the resource. `--timeout` is how long
the run may take, in seconds (an hour by default, a day at most). The CLI reads `ONE_URL` and
`ONE_API_KEY`, like `ever-one call`.

A run starts only on a target that runs one-off commands (the `jobs_one_off` capability): a
workspace's servers do. A resource that is not placed on a target is refused.

**A protected environment** (`production` is protected by default) holds the values people
guard most, and a run there sees them. So a run in one needs `jobs:run-protected` besides
`jobs:run`: owners and admins hold it, and a custom role may. Without it, `jobs.run` answers 403
before anything else is checked and starts nothing. Every run is in the audit log
(`jobs.run`, with its resource, process and number of arguments); a run in a protected
environment is marked `protected: true` there. Canceling a run needs `jobs:run` only.

**Inside a replica** (`mode: exec`): a run of `jobs.run` with `mode: "exec"` runs its command
inside a ready replica of its process instead of a container of its own, for a task that needs
the live container's state: its files, its memory, what it holds open. It shares the replica's
image, variables, secrets, volumes, network and limits, so it takes no `cpu_millis` or
`memory_mib`, and its own variables are plain values over the replica's. With no replica of the
process ready it fails to start (`start_error`) and runs nothing. A run that is canceled or runs
past its deadline gets `TERM`, then `KILL` 30 seconds later; a replica that goes ends it. A target
runs these only when it says so (the `jobs_exec_mode` capability): a server whose agent reports
`extra.jobs.exec` in its facts, which the agents from this version on do; elsewhere, `jobs.run`
refuses the mode. The audit entry carries the mode.

### What happens

`jobs.run` records the run (`pending`) and starts the durable program `jobs.run`:

1. **start**: the target is asked to start the run. The run's id is the idempotency key, so a
   retried step starts it once. The run turns `running`. A target that cannot be reached is
   waited for. A refusal (the process does not run there, a bad request) ends the run `failed`,
   with the target's words in `error`.
2. **wait**: the run's status is read every 2 seconds until it ends. It ends `succeeded` (exit
   code 0), `failed` (another code, or `oom` when the engine killed it for its memory),
   `timed_out` (it ran past its deadline: stopped with a 30-second grace, then killed) or
   `canceled`. A target that reports nothing for 5 minutes past the run's deadline leaves it
   `unknown`.

If the program itself fails (a step's tries run out, or 26 hours pass), the run is stopped on its
target where it can be reached and recorded `failed` (it never started) or `unknown`, with the
program's error.

`jobs.cancel` (or `ever-one jobs cancel <run>`) signals the program, which stops the run on its
target and records it `canceled`. An ended run stays as it ended, including one that ended on its
target before the cancel reached it.

### History

Each run is a row with:

- the command as given, the process, the resource, the target and where it ran;
- its status, exit code, reason (`completed`, `failed`, `oom`, `timeout`, `killed`,
  `start_error`), the error when it could not start, and its output's tail;
- who asked, and when it was queued, started and ended.

A row never holds a variable's value or a run's input.

**How long it is kept.** A job keeps its last 100 runs or its runs of the last 30 days, whichever
keeps more (a job's `keep: {runs, days}` changes both); a run that failed or timed out stays 90
days. A one-off run is kept the same way per resource, with those defaults. A run that has not
ended, and a job's newest run, are never removed. `jobs.prune` removes the rest once a day (04:15
UTC). The full logs are the `logs` plugin's, with their own retention.

```sh
ever-one jobs runs [--resource res_…] [--json]
ever-one jobs get jrn_…
ever-one jobs cancel jrn_…
ever-one jobs list [--resource res_…] [--state failing|suspended|missed] [--json]
ever-one jobs show job_…
ever-one jobs trigger job_…
ever-one jobs suspend job_…
ever-one jobs resume job_…
```

`jobs.list` lists a workspace's jobs, newest first: each with its schedule, zone, command,
process, suspension and failure count, and how its newest run ended (`last_status`). `state`
keeps the `failing` (a failure count above 0), `suspended` or `missed` (its newest run missed)
ones. `jobs.get` shows one job, with `next`: its next five occurrences in UTC, read in its zone
(none for a suspended job or one without a schedule).

**Run now** (`jobs.trigger`) runs a job once, now: a one-off run of the job as its current
release has it (its command or script, its own variables, its mode, its deadline and limits), on
its resource's target, with `trigger: manual` and the job's id, so it is in the job's history
(`GET /v1/jobs/{job}/runs`). Its schedule, suspension and failure count are unchanged: a run now
that fails is not one of the failures in a row. It needs `jobs:run` (and `jobs:run-protected` in
a protected environment) and takes a `key` as `jobs.run` does. The job's own variables are read
from its release when the run starts, so no value is kept with the run.

## On a server

The node agent starts the run from the process it runs for the resource (its image, its variables
with secrets fetched just in time, its files and volumes), or from an image. The container is
labelled `ever.run`, never restarted, and removed when the run ends. A system run (another part of
the platform's work, such as a backup) may also get the agent's tools at `/ever/bin` (read-only),
a scratch directory at `/ever/scratch` (emptied in every outcome) and a standard input that is
never written to disk. A user's run gets neither. When the agent starts, it removes the run containers and
scratch directories that a run left behind when the agent stopped.

## Scheduled jobs on a server

A workload's `jobs[]` entry with a `schedule` fires on the server its process runs on. The deploy
sends it to the server with the workload, and the server's agent fires it at each occurrence, in
the job's `timezone` (UTC when it names none), while One or the link to it is down too.

An `app` or `stack` resource declares its jobs in its spec, under `jobs` (at most 50). Each runs
from one of the resource's processes (`process`; the first when it names none):

```json
{
  "image": "ghcr.io/acme/shop:1.4",
  "processes": [{ "name": "web", "ports": [{ "name": "http", "port": 8080 }] }],
  "jobs": [
    { "name": "report", "schedule": "0 2 * * *", "timezone": "Europe/Berlin",
      "command": ["bin/report", "--yesterday"], "retries": 2, "memory_mib": 512 },
    { "name": "vacuum", "schedule": "@weekly",
      "shell": { "interpreter": "bash", "script": "bin/vacuum && echo done" } },
    { "name": "migrate", "command": ["bin/migrate"] }
  ]
}
```

A job gives `command` (exec form, with `args`) or `shell` (a script of at most 16 KiB run as
`sh -c` or `bash -c`, for an image without an exec-form entry point). Its own `env` holds plain
values set or replaced for the job only; its process's secrets and outputs come with the process.
`cpu_millis` and `memory_mib` override the process's limits; `mounts` names the process's volumes
it gets (all by default). `keep`, `notify_on_success` and `max_consecutive_failures` are below.
A job without a `schedule` runs only when asked (`ever-one run`).

`mode: exec` runs each of the job's runs inside a ready replica of its process, as a one-off run
with `mode: "exec"` does (above): with the replica's limits, mounts and secrets, so such a job
sets no `cpu_millis`, `memory_mib` or `mounts`, and its own `env` holds plain values. An
occurrence with no replica ready fails to start, which counts as a failure. A server whose agent
does not say it runs commands inside a replica refuses a workload with such a job before
anything is applied.

A standalone `job` resource (kind `job`: its `image`, `command`, `schedule`, `timezone` and
`max_consecutive_failures`) makes one job named after the resource, from its own image. It has
no `mode`: it has no process running for a run to go inside.

**The schedule** is five fields (minute, hour, day of month, month, day of week, with ranges,
lists, steps and names such as `MON-FRI`) or one of `@yearly`, `@monthly`, `@weekly`, `@daily`
and `@hourly`, read in the job's `timezone` (an IANA zone; UTC when it names none). A schedule or
zone the servers could not fire is refused when the spec is written.

**A new release** changes what the job runs from its next occurrence: the release's image and
configuration of its process. A run still going keeps the image it started with, and its run
keeps the release it started on.

Each occurrence is a run of the job's process, like a one-off run: its image, variables, secrets,
files and volumes (all of them, or none with `"mounts": []`), never restarted.

- **Concurrency:** while a run of the job still goes, `forbid` skips the occurrence, `replace`
  stops that run and starts the new one beside it while it stops, and `allow` runs both.
- **At most 4 runs at once** on a server: the others wait, oldest first, and one that cannot
  start within `starting_deadline_s` (300 by default) is missed. The agent looks once a second,
  so a run may start up to a second past its deadline, and a deadline of 0 still runs what fires
  on time.
- **Deadline:** a run past `active_deadline_s` (an hour by default) is stopped (30 seconds'
  grace, then killed) and ends `timed_out`.
- **Retries:** a failed or timed-out run is tried again up to `retries` times, after
  `backoff.base_s` seconds, then twice as long each time, at most `backoff.max_s`.

The agent reports each run (started, ended with its exit code and reason, skipped, missed) to One
over its link. While the link is down the reports wait on the server, in
`<state>/job-reports.jsonl`: at most 1,000 of them for at most 7 days, the oldest going first. They
go to One once the link is back, at most 32 on their way at a time; one that the link took and did
not send (it was cut off) goes again. One keeps them as runs (below).

**After the agent or its server was down**, each job runs its newest occurrence that is still
within `starting_deadline_s`, once. The occurrences before it are reported missed ("the agent was
not running"), at most 7 days back. A run that was going when the agent stopped is reported
`unknown`: its container is removed when the agent starts again. A retry that was waiting for its
back-off still starts. The agent keeps what it needs for this in `<state>/job-schedule.json`
(schedules, times and run keys, no variable values).

On a server a job gets all of its process's volumes or none: a `mounts` list that names some of
them gets them all.

**A suspended job** fires nothing on the server, and the occurrences that pass while it is
suspended are not reported missed; a run already going goes on. Each apply tells the agent which
of the resource's jobs are suspended, and One tells it again between applies when a job is
suspended or resumed (the `jobs.suspend` command, below). A resumed job fires from its next
occurrence.

### In One

**A job's row.** When a resource's current release changes, One keeps a row for each of the
release's jobs: where it belongs, its schedule and zone, the release, its process and command (a
script as its interpreter runs it), its deadlines. A job the new release no longer has is marked
deleted, and so are a deleted resource's jobs; their runs stay. A restored resource's jobs come
back with its release.

**Its runs.** What the server reports of each attempt becomes a run of the job, trigger
`schedule`, in `jobs.runs.list` with the one-off runs: its occurrence and attempt, status, exit
code, reason, output's tail, the server it ran on, the release, and its start and end as the
server saw them. A server reports only the jobs of resources placed on it; another server's
report for the resource is dropped. An attempt is one row (by its run key): a report sent twice is
kept once, and a report only moves the row forward (`running`, then `unknown`, then how it ended),
never back. A skipped or missed occurrence is a run that never started. A report of a job the
release does not define (the server still runs an older release) keeps its run under a row made
for that job.

**Occurrences nobody reported.** Every minute `jobs.watch` compares each scheduled job's
occurrences with its runs. An occurrence with no run once its starting deadline and two minutes
more have passed gets one:

- `missed` (reason `not_reported`) when the target is reachable: its agent is linked (a server),
  or, for a target without an agent, its health is `healthy` or `degraded`;
- `unknown` when it is not, or has not told its health yet: the server's buffered reports move
  the row on when they arrive.

A report of that attempt that arrives later still corrects the watch's `missed`. The watch looks
at most 7 days back and records at most the newest 100 occurrences per job per pass; a suspended
or deleted job is not watched.

**Failures in a row.** A run of the job that failed or timed out adds one to the job's
`consecutive_failures` (and sets `failing_since`); the first success after it sets them back. Only
the job's newest run counts: an older attempt reported late changes neither. A missed occurrence
is not a failure.

**Suspension.** A job whose `max_consecutive_failures` is above 0 (it is 0, never, by default) is
suspended when its count reaches it: reason `auto_disabled`, event `job.disabled`. People suspend
and resume a job with `jobs.suspend` and `jobs.resume` (reason `manual`). A resumed job keeps its
count: its next success sends `job.recovered`, and a failure while the count is still at the
threshold suspends it again. The job's target hears of each change at once; a target that could
not be told (a server whose link is down) is told by `jobs.push`, every minute, once it can be.
`jobs.suspend` and `jobs.resume` answer the job with `target`: `told`, `later` (it will be) or
`nothing` (no target, or one that does not fire jobs itself).

## A server's tasks

Each of a workspace's servers has built-in maintenance tasks, which One runs on the server itself:

| Task | What it does | Schedule (UTC) |
|---|---|---|
| `engine.prune` | removes the images nothing on the server needs; the current release and the rollback set of each workload stay | daily at 03:30 (`30 3 * * *`) |
| `os.updates_check` | lists the pending operating system updates, the security ones apart, and applies none; a server without `apt` is skipped | Mondays at 05:00 (`0 5 * * 1`) |

A task is a job of the server (`scope: server-task`): it has a schedule a person may change (and
a zone), a history of runs, "run now", suspension, and the job events of every job (`job.failed`,
`job.recovered`, `job.disabled` with a threshold). Its tasks exist once the server's agent has
linked, or once they are listed. One fires a task when its next occurrence has come (checked each
minute), once per occurrence; a server that was down runs one for the occurrences it missed. A
run's `tail` is what the task found: the images it removed, or the security updates' packages.
The agent's own prune when its disk is above 80 % in use goes on beside `engine.prune` and is not
a run. A server whose agent is older than this spec answers no task: its runs fail with that
reason.

```sh
ever-one call jobs.server_tasks.list '{"server": "tgt_…"}'
ever-one call jobs.server_tasks.trigger '{"server": "tgt_…", "task": "engine.prune"}'
ever-one call jobs.server_tasks.update '{"server": "tgt_…", "task": "engine.prune", "schedule": "15 4 * * *", "timezone": "Europe/Berlin"}'
```

### Host tasks

A host task is a command run on a workspace's own server itself, outside every container: a
command, or a script of at most 64 KiB run as `sh -c`, with a timeout (an hour by default, a day
at most) and a schedule, or none (run now only). It runs as `root`, or as the host user the
server's flag names.

- **Off by default.** A server's host tasks are on only once someone holding `jobs:host-tasks`
  turns its flag on (`jobs.host_tasks.flag`, audited). While it is off, a host task cannot be
  added or run, and a scheduled one does not fire. A platform server is no workspace's and has
  none.
- **Its own permission.** Adding, changing, running or removing a host task needs
  `jobs:host-tasks` besides the action's own (owners and admins hold it; a custom role may). Each
  is audited.
- **A job of its server** (`scope: host-task`), listed with its built-in tasks: schedule, zone,
  suspension, history, run now, and the job events. A run is a one-off run (`jobs.run`'s program):
  its deadline is the task's timeout and a cancel stops it.
- **Where it runs:** on a target that claims `jobs_host_tasks`: a server whose agent says it runs
  them (`extra.jobs.host`), and the fake target. Where the agent runs as a service of the host,
  a host task is a process of the host. Where the agent runs in a container, it is a short-lived
  helper container of the agent's own image (privileged, as root, with no network of its own and
  the host's `/proc` read-only) that enters the host's mount, UTS, IPC, network and process
  namespaces (`nsenter`); stopping the helper stops the task. Either way the task runs under the
  host's `timeout` (`TERM` at its timeout, `KILL` 30 seconds later) and, for a user other than
  `root`, under `runuser`, so the host needs `timeout` and `runuser` (coreutils and util-linux).

A container job or run on the same server is not affected by the flag.

```sh
ever-one call jobs.host_tasks.flag '{"server": "tgt_…", "enabled": true}'
ever-one call jobs.server_tasks.create '{"server": "tgt_…", "name": "disk-report", "script": "df -h", "timeout_s": 120, "schedule": "0 6 * * *"}'
ever-one call jobs.server_tasks.trigger '{"server": "tgt_…", "task": "disk-report"}'
ever-one call jobs.server_tasks.delete '{"server": "tgt_…", "task": "disk-report"}'
```

## In the console

- **A resource's Jobs tab** (`app`, `stack` and `job` resources) lists its jobs, each with its
  schedule, its state and how its newest run ended, and every run of the resource, newest first:
  its jobs' runs and the commands run once, each with the last lines of its output. **Run a
  command** runs one once (`jobs.run`): the line is split into arguments as a shell splits words,
  and no shell runs it.
- **A job** opens in a panel beside its list: its next five occurrences in its own time zone and in
  the viewer's, its runs, and **Run now**, **Suspend** and **Resume**.
- **Jobs**, in the workspace's navigation, lists every job of every resource and server. The
  failing, the suspended and those that missed their last occurrence are each a filter, kept in the
  address.
- **Tasks**, on a server's page, lists the server's built-in tasks and its host tasks. Who holds
  `jobs:host-tasks` turns host tasks on and off there, adds one, and removes one.

A run that goes has **Stop** (`jobs.cancel`) in every list of runs. A run that a server started on
its own schedule has none: no program of One holds it, and it stops at its own deadline.

Each button is shown to who may use it, by the rights in the table below. In a protected
environment, somebody without `jobs:run-protected` is told so in place of the buttons that run
something. The server checks each request again.

## Actions and routes

Each action is a route under `/v1/jobs`, an assistant tool and an MCP tool. `{server}` is a server
of the workspace, by its own id (`srv_…`) or its target's (`tgt_…`).

| Action | Route | Permission |
|---|---|---|
| `jobs.run` | `POST /resources/{resource}/run` `{command, process?, timeout_s?, cpu_millis?, memory_mib?, key?, mode?}` | `jobs:run`; in a protected environment `jobs:run-protected` too |
| `jobs.runs.list` | `GET /runs?resource=&before=&limit=` | `jobs:read` |
| `jobs.runs.get` | `GET /runs/{run}` | `jobs:read` |
| `jobs.cancel` | `POST /runs/{run}/cancel` | `jobs:run` |
| `jobs.suspend` | `POST /{job}/suspend` | `jobs:write` |
| `jobs.resume` | `POST /{job}/resume` | `jobs:write` |
| `jobs.list` | `GET /?resource=&state=&before=&limit=` | `jobs:read` |
| `jobs.get` | `GET /{job}` | `jobs:read` |
| `jobs.trigger` | `POST /{job}/trigger` `{key?}` | `jobs:run`; in a protected environment `jobs:run-protected` too |
| `jobs.runs.list` | `GET /{job}/runs?before=&limit=` (a job's runs; `job=` on `/runs` too) | `jobs:read` |
| `jobs.server_tasks.list` | `GET /servers/{server}/tasks` | `jobs:read` |
| `jobs.server_tasks.update` | `POST /servers/{server}/tasks/{task}` `{schedule?, timezone?, suspended?}` | `jobs:write` |
| `jobs.server_tasks.trigger` | `POST /servers/{server}/tasks/{task}/trigger` | `jobs:run`; a host task `jobs:host-tasks` too |
| `jobs.host_tasks.flag` | `POST /servers/{server}/host-tasks` `{enabled, run_as?}` | `jobs:host-tasks` |
| `jobs.server_tasks.create` | `POST /servers/{server}/tasks` `{name, command \| script, timeout_s?, schedule?, timezone?}` | `jobs:host-tasks` |
| `jobs.server_tasks.delete` | `DELETE /servers/{server}/tasks/{task}` (a host task) | `jobs:host-tasks` |

`jobs.run` answers `201` with `{id, program}`. With a `key` it has seen for the resource, it
answers `200` with that run (`replayed: true`) and starts nothing. `jobs.suspend` and
`jobs.resume` name the job by its id (`job_…`, in each job event), or, as actions, by `resource`
and `name`; they answer the job: its `suspended`, `suspend_reason`, `suspended_at`,
`consecutive_failures`, `failing_since`, `max_consecutive_failures` and `target`.

Permissions: `jobs:read`, `jobs:run`, `jobs:run-protected`, `jobs:write`, `jobs:host-tasks`.
They are workspace role permissions: a member's role holds
`jobs:read` and `jobs:write`, an admin's and an owner's all of them, and a custom role may hold
any.

## Events

On the realtime topic `jobs:<workspace>`: `job.run.queued` (one-off runs), `job.run.started` and
`job.run.ended`, each at most once per run: started when it is seen running, ended when it ends (a
skipped or missed occurrence sends only `job.run.ended`). Each carries `run_id`, `job_id`,
`resource_id`, `status`, `exit_code`, `reason`, `started_at` and `ended_at`: never a variable, an
input or the output.

A scheduled job's runs also send the job's events, on the same topic:

| Event | When |
|---|---|
| `job.failed` | a run failed or timed out |
| `job.recovered` | the job's newest run succeeded after failures |
| `job.succeeded` | a run succeeded, when the job's `notify_on_success` is on |
| `job.missed` | an occurrence did not run (the server said so, or `jobs.watch` found no report) |
| `job.disabled` | the job was suspended after `max_consecutive_failures` failures in a row |

Each carries `workspace_id`, `project_id`, `environment_id`, `resource_id`, `job_id`, `job` (its
name), `run_id`, `occurrence`, `attempt`, `status`, `exit_code`, `reason` and
`consecutive_failures`. They are in the notification catalogue under the category `jobs`: a team
rule naming the category or the events sends them, to members who hold `jobs:read`; no default
rule does. A job's failures are one notice that `job.recovered` resolves. A suspension by hand
sends no job event.
