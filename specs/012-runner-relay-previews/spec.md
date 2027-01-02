# Spec 012: Runner readiness, relay log frames and per-ref previews (R60, R102, R151)

**Parent:** [spec 001](../001-platform/spec.md) and its [rules](../001-platform/rules.md): R60 (the relay's frames), R102 (the runner contract mirrors Zero 055) and R151 (hosted sites on `one-<project>.ever.app`, previews on `one-<project>-<ref>.ever.app`, spec 001 D17).

| Part | Rule | What it covers |
|---|---|---|
| §1 | R60 | The `log` frame: its two carriers, the job events it carries, who sends them, and how the page reads them |
| §2 | R102 | `JobHandle.ready`, how each runner sets it, and what the console gates on it |
| §3 | R151 | Per-ref preview hosts: how a git ref becomes one DNS label, the data model, and what each plugin does |

---

## 1. Relay log frames (R60)

The console relay carries JSON text frames between a session's runner and the browsers attached to it. R60 lists the frames and their limits. This part defines the `log` frame.

### 1.1 The `log` frame

```rust
/// A log line or a job event. `entry` is a structured `LogEntry`; `data` is a JSON *string*: a
/// `LogEntry`, or a job event `{"name","data"}`. The relay checks the shape only.
Log {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    entry: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
},
```

- **Two carriers.**
  - `entry` is a structured `LogEntry` object (the R78 shape: timestamp, level, source and the rest).
  - `data` is a string. It holds either a `LogEntry` or a job event `{"name": …, "data": {…}}` (§1.2), encoded as JSON. Zero 050's codec writes a log line as base64 over JSON; the page reads both forms.
- **The relay checks the shape and passes the frame on as sent.**
  - An `entry` must be an object with a string `timestamp` and a known `level` and `source`. It is kept as a JSON value. Deserializing it into `LogEntry` would drop fields some writers send (`sessionId`), fill in an empty `tier`, which Zero 050 refuses, and refuse timestamps other writers accept.
  - The relay never parses `data`; that is the consumer's job.
  - A frame with neither carrier is refused.
- **Direction.** The frame goes from server to browser only. A consumer that does not understand it drops it.
- **Replay.** The relay keeps the last eight `log` frames of a session (`KEPT_LOGS`) and replays them before the exit, so a browser that re-attaches sees why the session ended.
- **Limits** (R60): 1 MiB per frame; `resize` up to 1000 × 1000; `ws`/`wss` URLs only.

Deployment log tails do not use the relay: they travel over SSE on `logs:<workspace>:<project>` (R78). Console *output* is never a log entry; it rides the relay live only.

### 1.2 Job events

The event names are a closed set in `crates/contracts/runner/src/lib.rs` (`relay_events`), shared by the agent, the console and the page.

| `name` | Producer | `data` | When |
|---|---|---|---|
| `checkout` | the runner agent | `{ok, result: "cloned" \| "no-repository" \| "failed"}` | before the program starts. An `error` frame is sent too, for terminals that only render errors. |
| `save` | the runner agent | `{ok, result?: "pushed" \| "nothing-to-commit" \| "disabled" \| "no-checkout"}` | on a writer's `save` (R64) |
| `push-back` | the runner agent | `{ok, result?: "pushed" \| "nothing-to-commit" \| "disabled"}`; `ok: false` is a failed push | after the program exits, before `exit` |
| `ended` | the console, on the platform side | `{why: "idle" \| "max-duration" \| "never-started" \| "never-ready" \| "runner-lost" \| "ended-by-member"}` | right before the platform's `exit closed\|crashed` |

A session without a clone URL has no checkout at all, and its push-back result is `disabled`.

### 1.3 Producers

- **The runner agent** (`crates/runner-agent/src/lib.rs`) sends its notes as `{"kind":"log","entry":<name>,"data":{…}}`, the shape every relay reads. An agent can be newer than the relay it dials (during a rolling deploy, or on a server the user connected with `ever-one connect`).
- **The relay** turns that shape into the event carrier for browsers: `Frame::parse` reads a `log` frame whose `entry` is a string as `Frame::event(name, data)`. `Frame::event` builds `{kind: "log", data: "{\"name\":…,\"data\":…}"}`.
- **The console** (`crates/plugins/console/src/lib.rs`) ends a session with a reason. It sends `Frame::event("ended", {why})` through `Relay::note`, which keeps and broadcasts it like a runner's `log` frame, and then the exit.
  - The reaper passes its own reason; a member who ends the session gives `ended-by-member`.
  - This is best-effort: a reaper on another replica reaches only the browsers attached to it. The reason is also stored in `p_console.sessions.ended_detail`, so a later page load can explain the end.
  - The job is stopped last, after the end is kept and sent. Its stop is owed from the moment the end is kept (`p_console.sessions.stop_asked_at`, written with the end) until the runner answers, because a runner need not give a job a deadline of its own, and a job whose stop is lost runs, billed, until it exits. Each ask is bounded to 10 seconds. The reaper asks again each pass for the stops that had no answer, at most 20 at a time and the longest waiting first. That covers a refusal, a runner that hangs, a runner the process does not have, and an ask cut off with its request or its process. A runner's `end` is idempotent, so asking again for a job that did stop costs one call.
  - A runner's `end` returns an error when the job was not stopped. Kubernetes reads a missing Job as stopped and any other refusal as an error, Docker reads only "no such container" as stopped, and Trigger.dev reads every non-2xx answer as an error.

### 1.4 The page

`packages/plugins/console/src/log-frame.ts` decodes a frame into `{kind: "event", name, data}` or `{kind: "entry", entry}`:
1. An `entry` object becomes an entry.
2. A `data` string is parsed as JSON, or as base64 over JSON. An object with a string `name` becomes an event. An object with `level`, `source` and `timestamp` becomes an entry.
3. An `entry` string (the agent's shape) becomes an event.
4. Anything else is dropped.

The terminal writes an entry as one dim line, made safe for the terminal. The console page shows:
- the results of `push-back` and `save`;
- for `checkout` with `ok: false`, "could not check out the repository: reconnect Git" (the actionable state of R63);
- for `ended`, why the session ended.

### 1.5 `ws` and `wss` only

The console's `relay_url` setting must be an `http`, `https`, `ws` or `wss` URL, and any other scheme is refused when the setting is read. The relay URL a session gets is always `ws://` or `wss://`.

---

## 2. Runner readiness (R102)

The runner contract mirrors Zero 055's durable execution provider. A handle says whether the job is ready to stream, and that gates what reaches the program.

### 2.1 The handle

```rust
pub struct JobHandle {
    pub id: String,
    pub runner: String,
    /// True once the job is up and can stream; gates attach (Zero 055). Never true
    /// unless `state` is `running`.
    #[serde(default)]
    pub ready: bool,
    pub state: JobState,
    pub ended_reason: Option<EndedReason>,
}
impl JobHandle {
    /// Readiness follows the state (`running` ⇒ ready), the rule every Zero 055 provider uses.
    #[must_use]
    pub fn new(id: impl Into<String>, runner: impl Into<String>, state: JobState,
               ended_reason: Option<EndedReason>) -> Self { /* ready = state == Running */ }
    /// Narrows readiness for a running job that cannot stream yet (pod not Ready, paused container).
    #[must_use]
    pub fn ready_when(mut self, ready: bool) -> Self { self.ready = ready && self.state == JobState::Running; self }
}

/// Starts `spec` on `runner`, refusing a kind it does not advertise (Zero 055).
///
/// # Errors
/// `OneError::Invalid("unsupported-kind: …")`; the runner's own.
pub async fn start_checked(runner: &dyn Runner, spec: &JobSpec) -> Result<JobHandle, OneError>;
```

- A handle without `ready` in its JSON parses as not ready.
- **Kinds.** The console and tasks start jobs through `start_checked`, so a runner is never asked for a kind it does not advertise. An unsupported kind is reported, never faked.
- **No `Runner::attach`.** The relay is the channel between the browser and the program. Readiness gates what reaches the program through it (§2.3).

### 2.2 How each runner sets readiness

| Runner | Starting | Running, ready | Running, not ready |
|---|---|---|---|
| local | — | the child has not exited | — |
| docker | `created`, or a container just started | `running` | `restarting`, `paused`. Starting a container that already exists reads its status instead of assuming it runs. |
| k8s | no `active` pod | `status.ready > 0`, the Job's count of pods that passed readiness (on by default since Kubernetes 1.24, GA in 1.29) | `active > 0` and `ready == 0`: a pod still Pending, for example while its image is pulled. A cluster that reports no `ready` field at all falls back to `active > 0`. |
| triggerdev | queued and unknown statuses | `EXECUTING`, `REATTEMPTING`, `FROZEN`, `WAITING` | — |
| a connected server | `queued` | `running` | — |

The k8s and docker mappings are pure functions (`map_job_status`, `map_container`), so they are unit-tested.

### 2.3 What the console gates on readiness

A console session is ready once its program runs and the runner has dialled the relay: the agent checks out, starts the PTY, and only then dials. That dial moves the session row to `running`.
- **The session.** Its JSON (list, show, create) carries `ready: bool`, which is `state == "running"`.
- **Input before ready is refused, never dropped.** While no runner is connected, `stdin` and `save` from a browser are refused, and the browser has already been told `state: "waiting"`, so the page reports "not ready" distinctly and never shows a dead channel.
- **The size is remembered.** A `resize` is always taken: the relay keeps the latest size and sends it to the runner first when it attaches. Without that, the terminal's first size would be lost when the browser attaches before the runner, and the program would stay at 80 × 24.
- **The browser socket itself is not refused before ready.** Re-attach and replay keep working.
- **Never ready.** For a `starting` session older than 45 seconds that has a job id, the reaper asks the runner for the job's status. If the runner says the job **ended** while the session never became ready, the session ends at once as `crashed`, with `ended {why: "never-ready"}`, instead of waiting for the 10-minute `never-started` window.
  - Only a definite answer counts. Each runner's `status` returns an error, never `Ended`, when it cannot say: Trigger.dev reads in-flight and unknown statuses as starting and returns an error for a non-2xx answer or one without a status; Docker reads only "no such container" as gone.
  - The session is ended only while it is still `starting`, and its job is stopped after that.

---

## 3. Per-ref previews (R151)

Spec 001 D17: hosted sites live on `one-<project>.ever.app`, and previews get `one-<project>-<ref>.ever.app`. One wildcard certificate covers `*.ever.app`; custom domains get their own certificates by ACME HTTP-01.

### 3.1 When a deployment gets a host of its own

- A deployment of the `preview` environment that names a `ref` gets a host for that ref.
- A preview deployment without a ref uses the environment's host, `<project>-preview`. A ref deployment never moves that host.
- Production and other environments have one host each.

### 3.2 From a git ref to a host

**Parsing.** `PreviewRef::parse(git_ref)` first validates the ref with a subset of `git check-ref-format`, then classifies it. Every ref a deployment names is checked, for every environment: an invalid ref is `400 invalid ref`, so nothing that reaches `git fetch` can be read as an option.

- It rejects: empty or over 255 bytes; ASCII control characters, space and `~ ^ : ? * [ \`; `..`; `@{`; `//`; a leading `-` or `/`; a trailing `/` or `.`; a `.lock` suffix.
- It classifies:

| Input | `PreviewRef` | Stored `ref_key` | Label fragment |
|---|---|---|---|
| `refs/heads/feature/x` or `feature/x` | `Branch("feature/x")` | `branch:feature/x` | `feature-x` |
| `refs/tags/v1.2` | `Tag("v1.2")` | `tag:v1.2` | `v1-2` |
| `refs/pull/42/merge`, `refs/pull/42/head`, `refs/merge-requests/42/head` | `Pull(42)` | `pr:42` | `pr-42` |
| 40 or 64 hex | `Commit(sha)` | `commit:<sha>` | first 8 hex |

**The label fragment, `dns_label(s)`.**
1. Lowercase.
2. Map every char outside `[a-z0-9]` to `-`. That includes `/`, `.`, `_`, `+`, `@` and non-ASCII; no punycode, to avoid homographs.
3. Collapse runs of `-`.
4. Trim `-` at both ends.

The result is LDH only, never starts or ends with a hyphen, and never has `--`. That keeps it valid under RFC 1123 §2.1 and the IDNA hyphen rule (RFC 5891 §4.2.3.1). A leading digit is allowed.

**Composing the host, `site_host(&HostRequest { slug, project_id, alias, zone, env_names, attempt })`.**

1. `p = dns_label(slug)` and `r = preview.label()`. For an environment's host, `r` is the environment name, and production has no `r`.
2. **Forced suffix.** The hash suffix is required when any of these hold, so a branch named `preview` can never take `<project>-preview`:
   - `r` is empty after sanitizing;
   - for a ref, `r` equals a built-in environment (`ENVIRONMENTS`) or an environment the project already holds a host for;
   - `p` is empty.
3. **Readable form.** At attempt 0, when no suffix is forced and `p-r` (or `p`) is at most 63 characters, the host is that label.
4. **Hashed form.** Otherwise:
   - `h` = 6 hex of FNV-1a-64 over `"{project_id}/{env}/{ref_key}#{attempt}"`: stable, and no dependency beyond what the crate has;
   - `rp` = `r` cut to 24 chars, trailing `-` trimmed;
   - `pp` = `p` cut to `56 − (rp.len()+1)`, trailing `-` trimmed. 56 is 63 minus the 7 chars of `-h`;
   - the label is the non-empty parts of `[pp, rp, h]` joined with `-`.
5. The host is `"{label}.{zone}"`: **always exactly one label under the zone**. The wildcard covers it, and the full name stays far under 253 chars.

The same rules bound environment hosts: an environment's host never has a label over 63 characters, whatever the slug (up to 120 characters) and environment name (up to 40).

**Collisions.** The `host UNIQUE` column of each plugin's `hosts` table decides. A host is reserved with `INSERT … ON CONFLICT DO NOTHING` over attempts 0..=4, re-reading this alias's own reservation after each conflict (a race with itself). After five attempts the error is `Conflict("no free host")`.
- Two refs that sanitize alike (`Feature/A` and `feature-a`): the first gets the readable host; the second gets the hashed form, from its own raw key, so it is stable.
- A ref label that equals another project's production label (`shop` + branch `blog` vs project `shop-blog`): the first reservation wins. Nothing is ever displaced, because a live URL never moves.
- A reservation is kept when the site is removed, so a branch deployed again gets its old URL back.
- Changing how new hosts are generated never moves an existing host: the reservations are authoritative.

**Examples** (a self-host zone `example.net` with no installation prefix; on `ever.app` every label starts with the prefix `one-` and the hashed forms leave room for it; slug `acme-careers`):

| Ref | Host | Why |
|---|---|---|
| `feature/new-header` | `acme-careers-feature-new-header.example.net` | readable form |
| `refs/pull/42/merge` | `acme-careers-pr-42.example.net` | pull request |
| `preview` | `acme-careers-preview-<h6>.example.net` | an environment's name: suffix forced |
| `3f2a9c1d…` (40 hex) | `acme-careers-3f2a9c1d.example.net` | commit |
| slug `acme-careers-and-jobs-portal` (28) + `dependabot/npm_and_yarn/some-very-long-package-name-1.2.3` | `acme-careers-and-jobs-portal-dependabot-npm-and-yarn-<h6>.example.net` | label is 59 chars |

**TLS and isolation.**
- `*.ever.app` covers exactly one label, which is why every host above is one label, and why a nested form such as `<ref>.<project>.ever.app` is ruled out. No per-preview certificates are issued, so there are no ACME rate limits to meet.
- The ingress puts a host under the wildcard certificate only when it is exactly one label under the zone (`is_zone_host`). A wildcard matches one label only (RFC 6125 §6.4.3).
- `ever.app` is not on the Public Suffix List, so a branch preview can set cookies for `Domain=ever.app`, which every site under it receives; with the zone listed, each preview would be its own site for cookies.
- Custom domains are for production only.
- `hosting-local` uses the same algorithm with zone `localhost`, where `*.localhost` is loopback (RFC 6761 §6.3).

### 3.3 Contract: `crates/contracts/deploy/src/lib.rs`

```rust
pub enum PreviewRef { Branch(String), Tag(String), Pull(u64), Commit(String) }
impl PreviewRef {
    pub fn parse(git_ref: &str) -> Option<Self>;     // validation as in 3.2
    pub fn key(&self) -> String;                     // "branch:feature/x" | "tag:v1" | "pr:42" | "commit:<sha>"
    pub fn from_key(key: &str) -> Option<Self>;
    pub fn label(&self) -> String;                   // dns_label fragment, unbounded
    pub fn checkout_ref(&self) -> String;            // what git fetches: name, refs/pull/42/head, sha
    pub fn is_branch(&self) -> bool;                 // false ⇒ check out detached, never push
}
/// What a site serves: an environment, or one preview ref of it (D17).
pub struct SiteAlias { pub environment: String, pub preview: Option<PreviewRef> }
impl SiteAlias { pub fn env(e: &str) -> Self; pub fn ref_key(&self) -> String /* "" for env */; }
pub struct HostRequest<'a> { pub slug: &'a str, pub project_id: &'a str, pub alias: &'a SiteAlias,
                             pub zone: &'a str, pub env_names: &'a [&'a str], pub attempt: u32 }
pub fn site_host(r: &HostRequest<'_>) -> String;
pub fn dns_label(s: &str) -> String;
pub fn is_dns_label(s: &str) -> bool;                // 1..=63, [a-z0-9-], no edge '-', no "--" at [2..4]
pub fn is_zone_host(host: &str, zone: &str) -> bool; // exactly one label under `zone`
```

- `DeployRequest` carries `preview: Option<PreviewRef>`.
- `DeployTarget::repoint` takes an `alias: &SiteAlias`.
- `ref_tag(ref_key)` is 8 hex of FNV-1a over the key. It names a ref where a ref's own name is not allowed: Kubernetes labels, meter ids. `hosting` and `hosting-local` share it.
- A pull request is fetched as `refs/pull/<n>/head` on GitHub and `refs/merge-requests/<n>/head` on GitLab; the project's Git provider decides. Both keep the key `pr:<n>` and the label `pr-<n>`.

### 3.4 Data model

Every alias of a site has a ref key. The empty key `''` is the environment itself, so a row without a ref keeps the meaning it always had.

| Table | Key |
|---|---|
| `p_hosting.hosts`, `p_hosting.sites` | `(project_id, env, ref_key)`; `renders.ref_key`; `sites.last_deployed_at` |
| `p_hosting_local.hosts`, `p_hosting_local.sites` | `(project_id, env, ref_key)`; `sites.host` stays unique, because the local proxy finds a site by its host |
| `p_deployments.pointers` | `(project_id, env, ref_key)`; `deployments.ref_key`, indexed with `(project_id, env, ref_key, created_at DESC)` |

Each plugin reaches this key in two migrations: the first adds `ref_key` with a unique index on the three columns, and the second makes that index the primary key. Code uses the three-column conflict target from the first step on, so a rolling update never runs code whose `ON CONFLICT` target the schema lacks.

### 3.5 What each plugin does

**`deployments`.**
- A deployment of `preview` that names a ref stores its `ref_key` and passes `preview` in `DeployRequest`.
- Going live, finding a newer serving deployment, setting the pointer and repointing are all scoped by `(project, env, ref_key)`.
- `GET /v1/deployments/current` returns `{env, ref, deployment, rolled_back}` rows: the environments, and the refs that serve or are being built.
- `POST /v1/deployments/rollback` accepts an optional `ref`, and the `deploy` action takes a `ref`.
- External targets report their own URLs, per environment.
- When `hosting` removes a preview (`hosting.preview_removed`), `deployments` deletes its pointer and publishes `deployment.preview_removed {project_id, env, ref}`. The ref's deployments stay in the history.

**`hosting`.**
- The host of an alias follows §3.2. `env_names` holds `ENVIRONMENTS` and the environments the project holds a host for.
- A site is selected by its alias. `EVER_ENV` is the environment (the build ran `0 build --target preview`).
- **Object names.** `site_name(project_id, env, ref_key)` hashes `"{project_id}/{env}"` when the key is empty, the same name an environment's objects always had, and `"…/{ref_key}"` otherwise. Labels add `ever-one/ref: <ref_tag>`, because a ref's name is not a valid Kubernetes label value (at most 63 characters of `[A-Za-z0-9-_.]`).
- **Sealed site tokens** bind the alias in their associated data: `hosting:{project}:{env}{ref_key}:{which}`. With an empty key it is exactly an environment's associated data. A ref key always holds a `:`, which an environment name cannot, so no two sites share one. (`ever-one reseal` names its associated data from columns only, which is why the key is appended as it is.)
- A render records its `ref_key` and reports `https://{host}`. Repointing sets `last_deployed_at = now()`.
- Re-applying every site on a configuration change covers production only.
- **Metering.** A ref's site is metered on its own: the event id is `hosting:{project}:{env}:{ref_tag}:{until}`, and the event data carries `ref`.
- **Removing old previews.** The hourly job `hosting.previews_reap` removes a ref's site that has not been deployed for `preview_ttl_days` (default 7): its Deployment, Service, Ingress, NetworkPolicy and Secret, then its `sites` row. The `hosts` row stays, so the URL comes back with the next deployment. It publishes `hosting.preview_removed {project_id, env, ref_key}` on `deployments:<workspace>`.

**`hosting-local`.** Hosts and repointing take the alias. Sites start on demand, so nothing removes old previews.

**`deploy-fake`.** URLs come from `site_host` with the alias.

**`tasks` and the runner agent.**
- `tasks` sets `ONE_RUNNER_BRANCH` from `PreviewRef::checkout_ref()`, and `ONE_RUNNER_DETACHED` for a ref that is not a branch.
- The agent checks out a detached ref with `git checkout -q --detach FETCH_HEAD`, and its push-back answers `disabled`.
- The agent refuses a branch that starts with `-`.

**The web app.** The project's deployments page lists **Previews** (ref, host link, deployment, last deployed) from `/v1/deployments/current`. Links open; nothing is framed (R10).

### 3.6 What a client sends

A client deploys a ref with `POST /v1/deployments {project, environment, ref}` and prints the URL it gets back. For a preview deploy run from CI, the ref is best found in this order:
1. an explicit `--ref`;
2. the CI's pull-request ref: on GitHub, `GITHUB_REF` of the form `refs/pull/<n>/merge` when `GITHUB_EVENT_NAME` is `pull_request*`; on GitLab, `refs/merge-requests/$CI_MERGE_REQUEST_IID/head`;
3. the CI branch (`GITHUB_HEAD_REF` or `GITHUB_REF_NAME`, `CI_COMMIT_REF_NAME`);
4. `git symbolic-ref --short HEAD`;
5. otherwise no ref, which means the environment's host.

The pull-request ref comes first because a fork's `main`, sent as a branch, would otherwise share the base repository's `branch:main` preview.

### 3.7 Settled choices

| # | Topic | Choice |
|---|---|---|
| 1 | Previews for every pushed branch or pull request | Previews come from explicit deploys only (`0 deploy`, the API, CI). The repository watch deploys production. Building every fork's pull request with `preview` secrets would let a stranger's code read them. `ever.yml` reserves the key `environments.branches` for a per-project opt-in. |
| 2 | A clash between a preview's label and another project's production host | The first reservation wins and nothing is displaced. An environment's name always forces the hash suffix. |
| 3 | How long a preview lives | Seven days after its last deploy (`preview_ttl_days`). The host reservation is kept. |
| 4 | Whether a ref deploy also moves `<project>-preview` | No. Only a preview deploy without a ref moves it. |

---

## 4. Tests

**Relay frames (§1).**
- `crates/plugins/console/src/relay.rs`: `scrollback_is_64_kib_and_logs_replay_before_the_exit`, `log_frames_take_both_carriers` (an `entry` object and a `data` string parse; a frame with neither, a non-string `data` or a malformed `entry` does not), `an_inline_entry_passes_through_as_sent`, `agent_notes_are_normalized`, `absent_carriers_are_not_serialized`, `platform_notes_are_kept_and_fanned_out`.
- `crates/runner-agent/src/lib.rs`: `notes_keep_the_shape_every_relay_reads`.
- `crates/plugins/console/src/lib.rs`: `relay_urls_follow_the_scheme`, including a refused `ftp://` base.
- e2e `console_stops`: a refused stop is asked again until the runner answers and never after that; a stop whose request went away is asked again; a stop waits for a runner that is not there.
- runner-docker `a_container_docker_did_not_remove_is_not_stopped`; runner-k8s `a_job_the_api_did_not_delete_is_not_stopped`; runner-triggerdev `a_run_the_api_did_not_cancel_is_not_stopped`.
- e2e `console_runs_a_program_and_streams_it`: with `vcs-fake` there is no clone URL, so a `log` frame before `exit` decodes to `{"name":"push-back","data":{"ok":true,"result":"disabled"}}`, and it is replayed on re-attach.
- `packages/plugins/console/src/log-frame.test.mjs`: "decodes both Labs carriers", "reads a log line as Zero 050's codec writes it", "drops a frame with neither carrier", "reads legacy runner notes", "a log line is one safe terminal line".

**Readiness (§2).**
- `crates/contracts/runner/src/lib.rs`: `ready_only_ever_goes_with_running` (a handle JSON without `ready` parses as not ready) and `an_unsupported_kind_is_refused_not_faked`.
- runner-triggerdev `trigger_states_map_like_labs`; runner-k8s `a_job_is_ready_when_its_pod_is` (`{"status":{"active":1}}` is running and not ready, `{"active":1,"ready":1}` is ready, `{"succeeded":1}` has ended); runner-docker `paused_and_restarting_containers_are_not_ready`.
- `relay.rs`: `a_browser_cannot_type_before_the_runner_is_ready` and `the_size_reaches_a_runner_that_attaches_later`.
- e2e `console_runs_a_program_and_streams_it`: `ready` is a bool on create, is `true` before the first output, and is `false` once the session has ended.

**Previews (§3).**
- `crates/contracts/deploy/src/lib.rs`: `hosts_follow_d17` and `hosts_follow_d17_for_refs`; `every_host_is_one_dns_label_under_the_zone` (120-character slugs with `.` and `_`, 40-character environments, unicode refs, `a__b`, refs that are all punctuation, attempts 0..=4); `long_refs_keep_a_readable_prefix_and_a_stable_hash`; `refs_that_sanitize_alike_get_distinct_hosts`; `refs_named_like_an_environment_never_take_its_host`; `refs_are_checked_like_git_check_ref_format`; `environment_hosts_never_exceed_63`.
- `crates/plugins/hosting/src/manifests.rs`: `only_one_label_zone_hosts_use_the_wildcard_certificate` and `site_names_of_environments_do_not_change`, which pins the names an environment's objects have.
- `meter.rs` in `hosting` and `hosting-local`: `preview_refs_meter_separately`.
- `crates/runner-agent/src/lib.rs`: `non_branch_refs_check_out_detached_and_never_push` and `a_ref_starting_with_a_dash_is_refused`.
- e2e `hosting_serves_one_preview_per_ref` (hosting-local, zone `localhost`):
  1. Deploy `preview` with the refs `feature/a`, `feature/b` and `refs/pull/7/head`. Each host answers with its own render.
  2. `<project>-preview` is untouched.
  3. Deploying `feature/a` again keeps its host.
  4. `/v1/deployments/current` lists the three refs.
  5. An invalid ref is `400`.

  The two `hosting-local` e2e tests run one at a time (a lock in the test file): durable consumers share the database, so a second app would pick up the first one's finished builds.
