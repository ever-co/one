# Spec 003: Operational surfaces and hosting

**Parent documents:**
- [spec 001](../001-platform/spec.md): US6 and decisions D4, D5, D13, D16, D17.
- [rules.md](../001-platform/rules.md): rules R70–R84 and R101–R109. It defines the "Zero 0NN" shorthand.
- [plan.md](../001-platform/plan.md) §3.10.

## 1. Scope

| Crate | Tier | What it does |
|---|---|---|
| `contracts/secrets` | T1 | Secrets backend trait, typed errors (`backend-unsupported`, `backend-token-unavailable`), name and environment rules, and the backend registry. Also the `SecretsDirectory` slot, which `console`, `hosting` and `deployments` use to inject env (R81) without depending on the `secrets` plugin. |
| `contracts/dns` | T1 | Read-only DNS lookups. `Unavailable` and "no record" are distinct results (R82). |
| `contracts/deploy` | T1 | Deploy targets (`deploy`, `repoint`, `status`), the deployment DTOs of Zero 049, and the `RuntimeEndpoints` slot that `surfaces` reads framework views through. |
| `contracts/logs` | T1 | Zero 050's `LogEntry` and query, plus the `LogSink` slot that runtimes and builds write through. |
| `contracts/project-registry` (extended) | T1 | Config writes as the person, as read-merge:<br>• the workspace `ever.yml`;<br>• a project's registry entry (`deploy.domains`);<br>• a project's data-repo `ever.yml` (`secrets.provider`, `sandbox`, `plugins`). |
| `secrets` | plugin | Names, selection, the API, export, the team posture view, and installing the resolver. |
| `secrets-ever` | plugin | Envelope-encrypted in Postgres; the default backend (D5). |
| `secrets-openbao` | plugin | OpenBao or Vault KV v2, authenticated by token or Kubernetes auth (D5). |
| `secrets-github` | plugin | GitHub Actions environment secrets. Write-only; values are sealed-box encrypted (D5). |
| `domains` | plugin | Add, verify, attach, detach and remove domains. Mirrors to `deploy.domains[]`. Re-verifies on a schedule. |
| `dns-doh` | plugin | DNS over HTTPS. The default resolver. |
| `dns-fake` | plugin | Tests and offline development. |
| `deployments` | plugin | Deployment rows, the current pointer per environment, promote and rollback through the target, ingestion, and the billing gate. |
| `deploy-fake` | plugin | Tests and offline development. |
| `logs` | plugin | Bounded storage, query, live tail (SSE) and retention. Message bodies are stored only when allowed (R79). |
| `compute` | plugin | Execution-backend selection (runner, sandbox), with team defaults and project overrides. Reports each backend as provisioned or not. |
| `hosting` | plugin | Ever-hosted runtimes on Kubernetes, at `one-<project>.ever.app` and on attached domains. Deploy target `ever` (D16, D17). |
| `hosting-local` | plugin | Self-host and development. The runtime runs as a child process behind a reverse proxy keyed on the Host header. |
| `renderer-zero` | plugin | Consumes `project.rerender_requested`: revalidate through `/__ever/revalidate`, or re-bake as a runner `rebake` job (R51). |
| `integrations` | plugin | Framework plugins, managed through `@ever-zero/plugin-admin` run by `0` in a runner `task` job (R83, R103). |
| `surfaces` | plugin | Framework views (`/_ever/api/v1/*`), validated fail-closed against kit 0.3.0's 22 kinds, and a Solid renderer (R71–R73, R101). |
| `tasks` | plugin | Run-to-completion work on runners: builds and `0 plugin …`, with logs, artifacts and results (decision 11). |
| `cli` | plugin | The RFC 8628 device grant (`/oauth/device/code`, `/oauth/token`) for `0 login`, and the hosted settings Zero 034's verbs read (R108). |

## 2. Decisions

1. **Roles are enforced** through permission verbs:

   | Who | Permission | Grants |
   |---|---|---|
   | viewer | `*:read` | names, lists and logs |
   | member | `secrets:write` | set a secret |
   | member | `domains:write` | add, verify, attach |
   | member | `deployments:write` | promote and roll back |
   | admin | `secrets:manage` | backend selection and team defaults, export |
   | admin | `compute:manage` | team defaults |

   Owners always hold everything (R81: they can always export).
2. **Selection is written to the Git file the framework reads:**
   - the **data repo's `ever.yml`** (`secrets.provider`, `sandbox`, `plugins`);
   - the **registry entry** (`deploy.domains[]`, with a single-value `deploy.domain` kept, R105).

   Divergence is measured against Git, not against the Postgres copy.
3. **Backend tokens in `ever.yml`.** The default backend is written as `secrets.provider: ever`: Ever One's own store. GitHub is `github`, OpenBao is `openbao` and Doppler is `doppler`; spec 030 adds more. Choosing a backend the installation does not have returns `backend-unsupported`.
4. **Envelope encryption.** In `secrets-ever`, each value gets a fresh data key. The value is sealed with that key, and the key is sealed with `ONE_SEAL_KEYS`. Both seals are bound to the value's address (workspace / scope / environment / name). Rotating the key ring re-wraps the data keys only.
5. **Domain challenges** follow Zero 052 byte for byte:
   - TXT `_ever-challenge.<name>` = `ever-verify=<32 hex>`;
   - or a CNAME from the same name to `<32 hex>.dcv.ever.internal`.

   **States:**
   - `VERIFYING` is set while a check runs.
   - No match means `FAILED`.
   - A lookup failure returns `verification-unavailable` and leaves the status unchanged.

   **Re-checks:**
   - Pending domains are re-checked every 5 minutes for 72 hours.
   - Verified domains are re-checked daily. A failed re-check does not detach anything; it flags the domain, and hosting stops serving TLS for it.

   **Uniqueness:** a verified name is unique across the installation. A second workspace can add the name, but it can only verify it once the first workspace releases it.
6. **Deployments are real.** Rows move `queued → building → ready|error|canceled` from target callbacks. A terminal status is sticky, a URL is learned once, and the row id differs from the render id. Promote and rollback call the target's `repoint`. A target that cannot re-point returns `unsupported`, never a fake success (R76). The billing gate is a slot that `billing` fills; without that plugin it is open.
7. **Logs are stored in Ever One, bounded.**
   - Ingest arrives through the `LogSink` slot (in-process) or `POST /v1/logs/ingest` (from runtimes, with a per-site token stored hashed).
   - **The runtime's side of ingest:** hosting gives every site it serves `EVER_LOGS_URL` (the ingest endpoint under the render base, which is the public URL unless `render_base_url` is set; an internal service URL in a cluster through `logs_ingest_url`, whose range must then be in `egress_allow`) and `EVER_LOGS_TOKEN`. A plain-`http` ingest URL, from either setting, must name a cluster service (`<svc>.<ns>.svc[.cluster.local]`): Zero's sink accepts no other plain-`http` host but loopback, and otherwise ships nothing (Ever One does not check it). The token is minted once per site through the `LogSinks` slot, best effort (a logs outage leaves a site without log shipping, never undeployed), and kept sealed (AAD `hosting:<project>:<env><ref>:logs`). It is revoked when the preview reaper removes the site, when its project or team is deleted, and when the sweep removes the site. With both set, a runtime posts `{"entries": [LogEntry, …]}` (Zero 050's `LogEntry`, at most 500 per call and 2 MB per body) with `Authorization: Bearer <token>`. Ever One answers 202; 401 means the token was revoked (or its project deleted), and the runtime stops shipping. Every preview ref is stamped with the `preview` environment. Ever One stamps the environment itself, so a runtime cannot write into another environment's logs. The runtime masks bodies and degradation details before sending (Zero's sink mask), and Ever One applies R79 again on store.
   - Bodies are stored only when `ONE_LOGS_RETAIN_BODIES=1` **and** the source is request, build, runtime or system, **and** the body does not look like content. Console bytes are never stored (R79).
   - Retention is a rolling window, 14 days by default.
   - The live tail is an SSE topic `logs:<workspace>:<project>`, authorized like every topic.
8. **Integrations run Zero's own module.** `0 plugin …` runs as a runner `task` job in the project's checkout (decision 15). Its JSON result returns over the task's result endpoint, and writes push back as the person. Ever One keeps no copy of the plugin catalogue (R103).
9. **Hosting.**
   - **Build.** A deploy is a runner `rebake` job: `0 build` in the checkout produces `ever.output/`, which is uploaded as an immutable render to storage (`renders/<project>/<render>.tar.gz`).
   - **Kubernetes (`hosting`).** Each project environment gets its own objects (decision 13). The runtime image is the runner image running `0 serve`, which downloads the render at start. Promote and rollback patch the render id: a re-point, not a rebuild.
   - **Local (`hosting-local`).** The same contract, served through a child process.
10. **The CLI** authenticates with the RFC 8628 device grant: `client_id=ever-cli`, scopes `project:read project:deploy`.
    - The issued token is an API key bound to one workspace, with those scopes, stored hashed.
    - Every verb after login uses the platform's own `/v1` API with that key.
    - `GET /api/projects/settings` implements Zero's `httpHostedSettings` (decision 17).
11. **Run-to-completion work is a `tasks` plugin.** Builds and `0 plugin …` are runner
    *tasks*: the agent's task mode runs a command in the checkout and reports back over three
    authenticated callbacks:
    - `log`: lines become `build` log records;
    - `artifact`: a tar.gz, kept in storage under `artifacts/`, 256 MiB at most;
    - `result`: the last JSON line of stdout.

    `task.finished` (topic `tasks:<ws>`) carries the caller's payload back. The caller reacts in
    its own consumer. Tasks honour the compute runner selection.
12. **`hosting-local` is opt-in.** It is a Host-routed reverse proxy on its own listener; sites
    are started on the first request, and a re-point swaps the process. It needs `serve
    --with-worker`, because sites run where requests arrive. Site processes get
    `EVER_REVALIDATE_TOKEN` and `EVER_UI_TOKEN` by name.
13. **`hosting` (Kubernetes)** puts each project environment in a Secret, a Deployment, a
    Service, an Ingress and a NetworkPolicy, applied server-side in the namespace the operator configures.
    - **Site container:** `ever-one site`. It fetches its render from a signed URL
      (`ONE_HOSTING_URL_KEY`, bound to the render and an expiry), unpacks it, and runs it. It runs
      as non-root with a read-only root filesystem and no service-account token.
    - **Hosts:** the platform host plus the attached custom domains.
    - **TLS:** wildcard for the zone, cert-manager for custom domains.
    - **Removal:** a domain that fails its re-check is removed from the Ingress.
    - **Dormancy:** stays dormant outside a cluster, or without the URL key.
14. **`renderer-zero`** applies the watch's decisions:
    - revalidate → `POST /__ever/revalidate` on the running runtime;
    - re-bake → a production deployment at the pushed commit, through a `Deployer` slot.

    Platform-initiated work reads the repo as the project's creator (`ProjectRef.created_by`).
15. **`integrations`** never keeps a catalogue. Every list and write is `0 plugin
    list|enable|disable|config … --json`. Exact argv is passed through `ONE_RUNNER_ARGV`, so JSON
    options with spaces survive. Writes push `ever.yml` back as the person. A census is a
    snapshot and is refreshed after every write.
16. **`surfaces`** fetches 048 views server-side with the runtime's UI token. It validates them
    fail-closed against kit 0.3's 22 kinds:
    - masked values are forced to dots;
    - socket URLs are dropped;
    - `iframe` and unknown kinds are rejected;
    - `action` routes must be internal.

    It answers distinct states: ok, empty, not-configured, not-found, refused, cannot-connect.
17. **CLI.** The device grant issues a 90-day API key at the token exchange, narrowed to the
    scopes' permissions; the device code is single use. `GET /api/projects/settings` serves Zero's
    `httpHostedSettings`; `resolve=1` requires `secrets:manage`.
18. **Guarantees the surfaces hold:**
    - **One place decides what serves.** A target reports a build `ready`. `deployments` moves
      the environment's pointer and calls the target's `repoint`, and only when no newer
      deployment already serves. So an older build that finishes late, or a canceled one, never
      goes live. Cancel stops the build's task. A promote into a never-deployed environment works.
    - **Hosts are reserved, unique across the installation.** A slug is unique per team only, so
      the second claimant of `one-<project>.ever.app` gets a stable suffixed host.
    - **Custom domains belong to their team.** A failed re-check only stops serving a domain that
      *was* verified, and only for its own team.
    - **Poison events** are dead-lettered (`one_consumer_failures`) after 8 attempts over 2
      minutes, so one bad event never stalls a consumer for every tenant. Ingest refuses the
      platform's `rnd_` render ids.
    - **Bounded memory.** Artifact uploads are single-use per task, at most two in memory; render
      bundles are served at most two at a time. `hosting-local` locks per host, so one broken site
      never blocks another.
    - **R79** applies to task output, which is kept only where log bodies are.
    - **Surfaces** links must be internal, `http(s):` or `mailto:`; `javascript:` and `data:`
      fail the view.
    - **Exports.** `GET /api/projects/settings?resolve=1` is an audited export. Device login can
      ask for it with the `project:secrets` scope, granted only to roles with `secrets:manage`.
    - **Kubernetes** sites get a NetworkPolicy: ingress only from the ingress controller; egress
      to DNS and the public internet only, plus operator-listed CIDRs.
    - **Also:**
      - `renderer-zero` never follows redirects.
      - A task whose command cannot start reports its failure.
      - A fast task is never reopened.
      - `/v1/hosting-local/status` needs a session.
    - **Console and development secrets (by design).** A console injects the `development`
      secrets its `ever.yml` declares. Anyone allowed to open a console can therefore use them,
      which is what a development environment is for. Production values never reach a console.

## 3. Acceptance

- Each surface works across the whole team and per project, and updates live: e2e
  `operational_surfaces_secrets_domains_deployments_logs`, with the fake target and fake DNS.
- Secrets are never stored in plaintext (envelope encryption). No API returns a value except
  the owner export. GitHub is write-only.
- Domain verification covers VERIFIED, FAILED and verification-unavailable.
- Deploy, promote and roll back work end to end on `hosting-local`, with a real build task,
  render, proxy, secret injection, rollback without a rebuild, a watch-driven re-bake and a
  revalidation: e2e `hosting_builds_serves_and_rolls_back_a_site`.
- The Kubernetes manifests of `hosting` are unit-tested.
- `0 login` completes a device grant against Ever One: e2e
  `cli_device_login_issues_a_scoped_single_use_key`.
- Integrations go through the framework's plugin admin: e2e
  `integrations_run_the_framework_plugin_admin`.
- The surfaces validator rejects a view it does not fully understand (unit tests over the kit's fixtures).
