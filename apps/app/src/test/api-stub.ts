// The stubbed API every page test runs on (spec 007 decision 4): fixtures keyed by path (or path
// and query), a `fetch` that answers from them, a quiet `EventSource`, and what jsdom lacks. The
// session asks `/v1/auth/me` as soon as it loads, so a test file imports this module before any
// plugin: `import "./test/api-stub";` as its first line (a bare import stays first when sorted).
// Every test file gets its own copy (vitest isolates files), so a test may swap fixtures freely.

/** A fixture that answers with a status of its own: 204, or a problem. */
class Answer {
  constructor(
    readonly status: number,
    readonly body?: unknown,
  ) {}
}
/** An environment as `GET /v1/resources/environments` lists it (spec 022). */
function environment(id: string, name: string, kind: string, isProtected: boolean) {
  return {
    id,
    project_id: "prj_1",
    name,
    kind,
    protected: isProtected,
    default_placement: null,
    labels: kind === "custom" ? { tier: "pre-release" } : {},
    source: "platform",
    created_at: "2026-11-07T09:00:00Z",
    updated_at: "2026-11-07T09:00:00Z",
  };
}
/** A variable as `GET /v1/secrets/variables` lists it (spec 030): a secret's value never is. */
function variable(
  id: string,
  scope: string,
  name: string,
  kind: string,
  extra: Record<string, unknown>,
) {
  return {
    id,
    scope,
    name,
    kind,
    secret: kind === "secret",
    phase: "runtime",
    inherit: false,
    multiline: false,
    literal: false,
    required: false,
    updated_at: "2026-11-07T09:00:00Z",
    ...extra,
  };
}

const me = {
  account: { id: "acc_1", email: "ana@example.com", name: "Ana Lopez", avatar_url: null },
  workspace: {
    id: "ws_1",
    name: "Acme",
    slug: "acme",
    role: "owner",
    personal: false,
    sso_provider: null,
    permissions: [
      "projects:read",
      "projects:create",
      "projects:write",
      "projects:manage",
      "projects:delete",
      "teams:read",
      "teams:manage",
      "teams:invite",
      "teams:delete",
      "teams:transfer",
      "access:read",
      "access:manage",
      "approvals:read",
      "approvals:manage",
      "console:read",
      "console:write",
      "console:create",
      "secrets:read",
      "secrets:write",
      "secrets:manage",
      "billing:read",
      "integrations:read",
      "integrations:write",
      "webhooks:read",
      "webhooks:manage",
      "notifications:read",
      "notifications:manage",
      "compute:read",
      "compute:write",
      "compute:manage",
      "deployments:read",
      "deployments:write",
      "deployments:create",
      "deployments:approve",
      "deployments:manage",
      "previews:read",
      "previews:manage",
      "previews:approve",
      "domains:read",
      "domains:write",
      "resources:read",
      "resources:write",
      "resources:delete",
      "resources:environments",
      "sources:read",
      "sources:write",
      "sources:manage",
      "logs:read",
      "jobs:read",
      "jobs:run",
      "jobs:run-protected",
      "jobs:write",
      "jobs:host-tasks",
      "tasks:read",
      "builds:read",
      "builds:create",
      "builds:manage",
      "registry:read",
      "registry:manage",
      "surfaces:read",
      "notifications:read",
      "audit:read",
      "keys:create",
      "programs:read",
      "deploy-flow:read",
      "deploy-flow:create",
      "accounts:read",
      "accounts:connect",
      "accounts:import",
      "admin:read",
      "assistant:use",
      "sso-oidc:manage",
    ],
  },
  workspaces: [{ id: "ws_1", name: "Acme", slug: "acme", role: "owner", personal: false }],
  via_api_key: false,
  session: { method: "email" } as { method: string; scope_workspace_id?: string },
};
const project = {
  id: "prj_1",
  workspace_id: "ws_1",
  slug: "careers",
  name: "careers",
  provider: "github",
  owner: "acme",
  repo: "careers",
  branch: "main",
  status: "active",
  visibility: "private",
  deploy_target: null,
  renderer: null,
  seeded_from: "template",
  registry_path: "projects/careers.yml",
  registry_committed: true,
  created_at: "2026-10-01T00:00:00Z",
  updated_at: "2026-10-02T00:00:00Z",
};
// The project the per-project pages open (`/projects/acme-site/…`).
const site = {
  id: "prj_2",
  workspace_id: "ws_1",
  slug: "acme-site",
  name: "Acme Site",
  provider: "github",
  owner: "acme",
  repo: "site",
  branch: "main",
  status: "active",
  visibility: "private",
  deploy_target: "ever",
  renderer: null,
  seeded_from: null,
  registry_path: "projects/acme-site.yml",
  registry_committed: true,
  created_at: "2026-10-01T09:00:00Z",
  updated_at: "2026-10-20T09:00:00Z",
  html_url: "https://github.com/acme/site",
  effective: {
    renderer: { value: "solid", source: "built-in" },
    deployTarget: { value: "ever", source: "project" },
  },
  watch: {
    status: "watching",
    installation: null,
    watched_ref: "refs/heads/main",
    last_rendered_sha: "a1b2c3d4e5f6",
  },
};
const deployment = {
  id: "dpl_1",
  projectId: "prj_2",
  project: "acme-site",
  env: "production",
  target: "ever",
  gitRef: "main",
  commit: "a1b2c3d4e5f6",
  renderId: "rnd_1",
  status: "ready",
  url: "https://one-acme-site.ever.app",
  provisioning: { status: "provisioned", url: "https://one-acme-site.ever.app" },
  source: "cli",
  createdAt: "2026-10-20T09:00:00Z",
  readyAt: "2026-10-20T09:02:00Z",
};
// Nothing chosen: the installation's defaults, provisioned, are in effect.
const runner = {
  selected: null,
  effective: "docker",
  source: "default",
  status: "local-default",
};
const sandbox = {
  selected: null,
  effective: "quickjs-wasm",
  source: "default",
  status: "local-default",
};
const domain = {
  id: "dom_1",
  name: "www.acme.test",
  status: "verified",
  challenge: {
    method: "dns-txt",
    record_name: "_ever.www.acme.test",
    record_value: "ever-verify=abc",
  },
  verified_at: "2026-10-20T09:00:00Z",
  last_checked_at: "2026-10-20T09:00:00Z",
  created_at: "2026-10-19T09:00:00Z",
  attached: [{ project_id: "prj_2", committed: true }],
  hsts: false,
  redirect: "none",
};
const task = {
  id: "tsk_1",
  project_id: "prj_2",
  purpose: "render",
  command: "0 build",
  runner: "docker",
  state: "done",
  exit_code: 0,
  error: null,
  output_tail: null,
  created_at: "2026-10-20T09:00:00Z",
  ended_at: "2026-10-20T09:01:30Z",
};
const cleanLog = {
  id: "log_1",
  requestId: "req_1",
  route: "/pricing",
  tier: "cached",
  cacheHit: true,
  provenance: {},
  timestamp: "2026-10-20T09:00:00Z",
  level: "info",
  source: "request",
  deploymentId: "dpl_1",
  env: "production",
  message: "GET /pricing 200",
  project: "acme-site",
};
// Served below its normal path; the detail is there because bodies are kept.
const degradedLog = {
  id: "log_2",
  requestId: "req_2",
  route: "/jobs",
  tier: "template-fill",
  cacheHit: false,
  provenance: {},
  timestamp: "2026-10-20T08:59:00Z",
  level: "warn",
  source: "request",
  deploymentId: "dpl_1",
  env: "production",
  message: "GET /jobs 200",
  degradation: [
    { kind: "safe-template", detail: "The plan failed validation." },
    { kind: "skeleton" },
  ],
  project: "acme-site",
};
const logs = { items: [cleanLog, degradedLog], nextCursor: null };
const secrets = (secret: string) => ({
  backend: "ever",
  source: "default",
  readable: true,
  git_backend: null,
  divergent: false,
  secrets: [
    {
      name: secret,
      environment: "production",
      readable: true,
      updated_at: "2026-10-20T09:00:00Z",
    },
  ],
});
const plan = {
  key: "pro",
  name: "Pro",
  description: "For growing teams.",
  price_minor: 0,
  paid: true,
  builder_hour_micro_usd: 100_000,
  self_serve: true,
  included: { runner_seconds: 36_000 },
  features: ["sso"],
  limits: {},
};
const tomorrow = new Date(Date.now() + 86_400_000).toISOString();
const anHourAgo = new Date(Date.now() - 3_600_000).toISOString();
// Single sign-on (spec 011): Acme's own IdP, active, with one domain verified and one pending.
const ssoConfig = {
  id: "ssc_1",
  label: "Acme SSO",
  issuer: "https://login.acme.test",
  client_id: "ever-one",
  has_secret: true,
  token_auth: "client_secret_basic",
  status: "active",
  jit_role: "member",
  session_hours: 12,
  email_trust: "claim",
  metadata_checked_at: "2026-10-21T08:00:00Z",
  created_at: "2026-10-20T09:00:00Z",
};
const ssoTeam = {
  config: ssoConfig,
  redirect_uri: "https://one.acme.test/v1/sso-oidc/callback/ssc_1",
  domains: [
    {
      id: "ssd_1",
      name: "acme.test",
      record_name: "_ever-sso.acme.test",
      record_value: "ever-sso=0123456789abcdef0123456789abcdef",
      status: "verified",
      verified_at: "2026-10-20T10:00:00Z",
      last_checked_at: "2026-10-21T08:00:00Z",
      created_at: "2026-10-20T09:30:00Z",
    },
    {
      id: "ssd_2",
      name: "eng.acme.test",
      record_name: "_ever-sso.eng.acme.test",
      record_value: "ever-sso=fedcba9876543210fedcba9876543210",
      status: "pending",
      verified_at: null,
      last_checked_at: null,
      // Within the 72 hours the server re-checks a pending domain by itself.
      created_at: anHourAgo,
    },
  ],
  enforced: false,
  required: null,
  linked: 2,
  members: 3,
  // This session went through Acme SSO ("Test and connect"), so it may require it.
  session_satisfies: true,
};
/** What `/v1/sso-oidc/required` answers in a team that requires Acme SSO. */
const ssoRequirement = {
  method: "sso:ssc_1",
  kind: "workspace",
  label: "Acme SSO",
  satisfied: false,
  start_url: "/v1/sso-oidc/start?config=ssc_1",
  connect_url: "/v1/sso-oidc/start?config=ssc_1&link=1",
};
const team = {
  id: "ws_1",
  name: "Acme",
  slug: "acme",
  role: "owner",
  personal: false,
  sso_provider: null,
  active: true,
  permissions: [],
  members: 3,
};

/** A program waiting for a person (spec 023). */
const program = {
  id: "prg_01",
  kind: "hello.wave",
  owner_plugin: "hello",
  subject: null,
  workspace_id: "ws_1",
  active_kind: "hello.wave",
  label: "start",
  status: "waiting",
  wait_reason: "human",
  ending: null,
  attempts: 0,
  last_error: "wave back to ada",
  parent_id: null,
  outcome: null,
  next_run_at: "2200-01-01T00:00:00Z",
  deadline_at: null,
  hard_deadline_at: null,
  signals: ["cancel", "wake"],
  created_by: "acc_1",
  created_at: "2026-11-09T09:00:00Z",
  updated_at: "2026-11-09T09:00:01Z",
  ended_at: null,
};

// Keyed by path, or by path and query where one path answers differently per query.
const fixtures: Record<string, unknown> = {
  "/v1/auth/me": me,
  "/v1/flags": {},
  "/v1/projects": {
    projects: [project, site],
    registry: null,
  },
  "/v1/projects/hosts": [
    {
      id: "github",
      label: "GitHub",
      connected: true,
      reconnect: false,
      login: "ana",
      connect_url: "/v1/vcs-github/connect",
      install_url: null,
    },
  ],
  "/v1/projects/hosts/github/owners": [{ login: "ana", kind: "user" }],
  "/v1/projects/defaults": {
    defaults: {},
    builtIn: { renderer: "solid", deployTarget: "ever", visibility: "private" },
  },
  "/v1/projects/registry": { connected: false },
  "/v1/projects/acme-site": site,
  "/v1/projects/acme-site/events": [
    {
      sha: "a1b2c3d4e5f6",
      class: "content",
      action: "revalidate",
      trigger: "push",
      outcome: "accepted",
      at: "2026-10-20T09:00:00Z",
    },
  ],
  "/v1/auth/providers": {
    email: true,
    providers: [
      { id: "github", label: "GitHub" },
      { id: "google", label: "Google" },
    ],
  },
  "/v1/auth/verify/preview": { email: "sam@acme.test" },
  "/v1/assistant/status": { configured: true },
  "/v1/assistant/conversations": [
    { id: "cnv_1", title: "Rename the site", state: "idle", updated_at: "2026-10-20T09:00:00Z" },
  ],
  "/v1/integrations": {
    state: "ready",
    refreshed_at: "2026-10-02T00:00:00Z",
    plugins: [
      {
        name: "@ever-zero/deploy-vercel",
        kind: "provider",
        category: "deploy",
        enabled: true,
        description: "DeployTarget plugin for Vercel",
        secretDescriptors: [{ name: "VERCEL_TOKEN", description: "A Vercel token" }],
      },
      { name: "@ever-zero/kit-html", kind: "library", category: "render", enabled: true },
    ],
    last_result: { action: "add", plugin: "@ever-zero/deploy-vercel", ok: true, result: null },
  },
  "/v1/integrations/catalog": {
    catalog: "@ever-zero/catalog",
    version: "0.1.6",
    commit: "9e70003",
    listed: true,
    plugins: [
      {
        package: "@ever-zero/deploy-vercel",
        name: "vercel",
        aliases: ["vercel"],
        group: "Deploy targets",
        addable: true,
        description: "DeployTarget plugin for Vercel",
        secrets: ["VERCEL_TOKEN"],
        installed: true,
      },
      {
        package: "@ever-zero/proto-rest",
        name: "rest",
        aliases: ["rest"],
        group: "Protocol plugins",
        addable: true,
        description: "REST and OpenAPI",
        secrets: [],
        installed: true,
        declared_only: true,
      },
      {
        package: "@ever-zero/deploy-aws",
        name: "aws",
        aliases: ["aws"],
        group: "Deploy targets",
        addable: true,
        description: "DeployTarget plugin for AWS",
        secrets: ["AWS_ACCESS_KEY_ID"],
        installed: false,
      },
    ],
    skills: [
      {
        name: "query-postgres",
        family: "data-source",
        rank: "default",
        description: "Query a Postgres database safely from a render",
        when: "Default for any Postgres-backed site",
      },
    ],
  },
  "/v1/secrets": { secrets: [{ name: "VERCEL_TOKEN", environment: "production" }] },
  "/v1/secrets?environment=production": secrets("DATABASE_URL"),
  "/v1/secrets?project=acme-site&environment=production": secrets("DATABASE_URL"),
  "/v1/secrets/posture": {
    team_default: null,
    projects: [{ slug: "acme-site", name: "Acme Site", backend: "ever", source: "default" }],
  },
  "/v1/secrets/backends": [{ id: "ever", configured: true, readable: true }],
  // Variables (spec 030): a value of each kind the tables show, and a bound secret manager.
  "/v1/secrets/variables?workspace=true": [
    variable("var_1", "workspace", "LOG_LEVEL", "plain", { value: "info", inherit: true }),
    variable("var_2", "workspace", "SENTRY_DSN", "secret", {}),
  ],
  "/v1/secrets/variables?project=acme-site": [
    variable("var_3", "project", "DATABASE_URL", "reference", {
      value: `\${{ postgres.DATABASE_URL }}`,
    }),
    variable("var_4", "project", "STRIPE_KEY", "external", {
      external: { binding: "bao-prod", path: "shop/stripe", key: "secret" },
    }),
  ],
  "/v1/secrets/bindings": {
    bindings: [
      {
        id: "sbd_1",
        backend: "openbao",
        label: "bao-prod",
        config: { addr: "https://bao.acme.test", mount: "secret" },
        credential: true,
        assignments: [{ project_id: "prj_1", environment_ids: [] }],
        updated_at: "2026-11-07T09:00:00Z",
      },
    ],
    managers: ["openbao", "aws", "gcp", "azure", "infisical", "doppler"],
  },
  "/v1/mcp/oauth/request": {
    client: { id: "mcc_1", name: "Claude", verified: false, destination: "claude.ai" },
    workspace: { id: "ws_1", name: "Acme" },
  },
  "/v1/teams/current": team,
  // Access control (spec 044): a binding, a group, a service account and its token.
  "/v1/teams/current/bindings": [
    {
      id: "rb_1",
      subject: { account: "acc_dana" },
      grant: { preset: "developer" },
      scope: { project: "prj_2" },
      source: "manual",
      expires_at: null,
    },
    {
      id: "rb_2",
      subject: { group: "grp_1" },
      grant: { preset: "deployer" },
      scope: { environment: "env_01JC0000000000000000000001", project: "prj_2" },
      source: "manual",
      expires_at: null,
    },
  ],
  "/v1/teams/current/groups": [
    {
      id: "grp_1",
      name: "release",
      description: "Ships production",
      sso_group: null,
      member_count: 1,
    },
  ],
  "/v1/teams/current/service-accounts": [
    { id: "acc_ci", name: "ci", tokens: 1, created_at: "2026-11-01T10:00:00Z" },
  ],
  "/v1/account/factors": {
    factors: [
      {
        id: "fac_1",
        kind: "passkey",
        name: "Work laptop",
        confirmed: true,
        created_at: "2026-11-02T10:00:00Z",
        last_used_at: null,
      },
    ],
    recovery_codes_left: 10,
  },
  // Approvals (spec 044): a delete waiting, and production's rule.
  "/v1/approvals/requests?state=pending": [
    {
      id: "apr_1",
      environment_id: "env_01JC0000000000000000000001",
      action: "delete",
      subject: "resource:res_web",
      requested_by: "acc_dana",
      reason: null,
      required: 1,
      recent_auth_minutes: 15,
      state: "pending",
      expires_at: "2026-11-26T10:00:00Z",
      created_at: "2026-11-23T10:00:00Z",
    },
  ],
  "/v1/approvals/rules/env_01JC0000000000000000000001": {
    environment_id: "env_01JC0000000000000000000001",
    project_id: "prj_2",
    rule: {
      required_approvals: 2,
      approvers: [{ account: "acc_dana" }],
      deployers: [],
      allowed_refs: ["main"],
      require_checks: [],
      wait_minutes: 0,
      recent_auth_minutes: 15,
      freeze: [],
      timeout_hours: null,
      applies_to: ["deploy", "promote", "rollback", "delete"],
      rollback_without_approval: true,
    },
    updated_at: "2026-11-20T10:00:00Z",
  },
  // As many as `team.members`: the owner, the viewer, and a member the viewer may manage.
  "/v1/teams/current/members": [
    {
      account_id: "acc_dana",
      email: "dana@acme.test",
      name: "Dana Lee",
      avatar_url: null,
      role: "owner",
      joined_at: "2026-09-01T10:00:00Z",
    },
    {
      account_id: "acc_1",
      email: "ana@example.com",
      name: "Ana Lopez",
      avatar_url: null,
      role: "admin",
      joined_at: "2026-09-02T10:00:00Z",
    },
    {
      account_id: "acc_sam",
      email: "sam@acme.test",
      name: "Sam Ortiz",
      avatar_url: null,
      role: "member",
      joined_at: "2026-09-03T10:00:00Z",
    },
  ],
  // The base roles (no label, as the server sends them) and one custom role.
  "/v1/teams/current/roles": {
    roles: [
      { name: "owner", label: null, base: true, permissions: ["projects:read", "teams:manage"] },
      { name: "admin", label: null, base: true, permissions: ["projects:read", "teams:manage"] },
      { name: "member", label: null, base: true, permissions: ["projects:read"] },
      { name: "deployer", label: "Deployer", base: false, permissions: ["deployments:create"] },
    ],
    catalog: ["projects:read", "teams:manage", "deployments:create"],
  },
  "/v1/teams/current/invitations": [
    { id: "inv_1", email: "sam@acme.test", role: "member", created_at: "2026-10-20T09:00:00Z" },
  ],
  "/v1/teams/current/audit": [
    {
      id: "aud_1",
      at: "2026-10-20T09:00:00Z",
      actor: { kind: "account", account: "acc_dana", session: "ses_1" },
      action: "team.renamed",
      target: "ws_1",
      data: {},
    },
  ],
  "/v1/teams/invitations/tok_1": {
    id: "inv_1",
    workspace_id: "ws_1",
    workspace_name: "Acme",
    email: "sam@acme.test",
    role: "member",
  },
  "/v1/billing": {
    provider: "stripe",
    plan,
    subscribed_plan: "pro",
    status: "active",
    standing: "active",
    reason: null,
    period_start: "2026-10-01T00:00:00Z",
    period_end: "2026-11-01T00:00:00Z",
    cancel_at_period_end: false,
    usage: [
      { meter: "runner_seconds", used: 7200, included: 36_000, overage_minor: 0 },
      { meter: "builder_seconds", used: 5400, included: 0, overage_minor: 15 },
      { meter: "control_plane_cents", used: 1000, included: 0, overage_minor: 1000 },
    ],
    spent_minor: 0,
    cap_minor: 10_000,
    credit_minor: 500,
    limit_minor: 10_500,
    percent: 0,
    alert: false,
    plans: [plan],
    can_manage: true,
    synced_at: null,
    builders: { count: 2, allowance: null },
    clusters: [{ cluster: "cloud:digitalocean", node_minutes: 131_400, fee_minor: 1000 }],
    rates: {
      builder_hour_micro_usd: 100_000,
      byo_server_month_minor: 300,
      node_month_minor: 300,
      hours_per_month: 730,
      cluster_minimum_minor: 1000,
    },
  },
  "/v1/billing/usage": [
    {
      id: "use_1",
      meter: "runner_seconds",
      quantity: 120,
      at: "2026-10-20T09:00:00Z",
      source: "console",
      detail: "session cs_1",
    },
  ],
  "/v1/webhooks": [
    {
      id: "whe_1",
      url: "https://hooks.acme.test/ever",
      description: "Ops",
      event_types: [],
      enabled: true,
      disabled_reason: null,
      failing_since: null,
      created_at: "2026-10-20T09:00:00Z",
    },
  ],
  // An endpoint's sheet (the keyboard check opens it): no deliveries yet.
  "/v1/webhooks/whe_1/deliveries": [],
  "/v1/webhooks/event-types": [
    { type: "deployment.created", description: "A deploy started.", fields: ["id", "project"] },
  ],
  // A team's notification channels, rules and log (spec 038 / H17).
  "/v1/notifications/channels": [
    {
      id: "nch_1",
      kind: "slack",
      name: "#shop-ops",
      config: { url: "…T0B0" },
      quiet_hours: null,
      digest: null,
      state: "active",
      failing_since: null,
      disabled_reason: null,
      updated_at: "2026-11-30T09:00:00Z",
      addresses: [],
    },
    {
      id: "nch_2",
      kind: "email",
      name: "Admins by email",
      config: { recipients: { roles: ["owner", "admin"] } },
      quiet_hours: null,
      digest: null,
      state: "failing",
      failing_since: "2026-11-29T09:00:00Z",
      disabled_reason: null,
      updated_at: "2026-11-30T09:00:00Z",
      addresses: [{ address: "oncall@acme.test", confirmed: true }],
    },
  ],
  "/v1/notifications/rules": [
    {
      id: "nrl_1",
      name: "Production alerts",
      scope: { environments: ["production"] },
      match: { categories: ["alerts"], min_severity: "warning" },
      channel_ids: ["nch_1"],
      delivery: "immediate",
      repeat_interval_s: null,
      builtin: null,
      enabled: true,
      updated_at: "2026-11-30T09:00:00Z",
    },
  ],
  "/v1/notifications/kinds": [
    {
      kind: "email",
      secret_fields: ["url", "api_key"],
      config_schema: { type: "object", properties: { recipients: { type: "object" } } },
    },
    {
      kind: "slack",
      secret_fields: ["url"],
      config_schema: {
        type: "object",
        properties: { url: { type: "string", description: "The incoming webhook's URL" } },
        required: ["url"],
      },
    },
  ],
  "/v1/notifications/catalogue": [
    {
      event_type: "alert.firing",
      category: "alerts",
      default_severity: "warning",
      default_on: true,
      title: "{rule} is firing",
      resolved_by: "alert.resolved",
      fields: ["Rule", "Value"],
    },
  ],
  "/v1/notifications/preferences": {
    per_event: { alerts: "+push" },
    muted_projects: [],
    quiet_hours: { start: "22:00", end: "07:00", critical_bypass: true },
    digest: { cadence: "daily", at: "08:00" },
    timezone: "Europe/Berlin",
  },
  "/v1/notifications/webpush": {
    public_key:
      "BEl62iUYgUivxIkv69yViEuiBIa-Ib9-SkvMeAtA3LFgDzkrxZJjSgSnfckjBJuBkr3qBUYIHBQFLXYp5Nksh8U",
    devices: [
      {
        id: "nch_dev1",
        label: "Firefox on Linux",
        min_severity: "critical",
        state: "active",
        created_at: "2026-11-30T09:00:00Z",
      },
    ],
  },
  "/v1/notifications/deliveries": [
    {
      id: "dlv_1",
      notice_id: "ntc_1",
      event_type: "alert.firing",
      title: "web CPU is firing",
      channel_id: "nch_1",
      channel: "#shop-ops",
      kind: "slack",
      status: "failed",
      suppressed_reason: null,
      attempts: 1,
      last_status: null,
      last_error: "permanent: the provider refused it (400)",
      latency_ms: 8,
      created_at: "2026-11-30T09:00:00Z",
    },
  ],
  "/v1/compute": {
    runner,
    sandbox,
    runners: [{ id: "docker", provisioned: true }],
    sandboxes: [{ id: "quickjs-wasm", provisioned: true }],
  },
  "/v1/compute/servers": [
    {
      id: "srv_1",
      runner: "byo:srv_1",
      name: "box-1",
      kind: "byo",
      provider: null,
      size: null,
      region: null,
      ipv4: null,
      info: { os: "linux", arch: "amd64", cpus: 8, memory_mib: 16_384, version: "0.3.1" },
      status: "online",
      created_at: "2026-10-01T00:00:00Z",
      last_seen_at: "2026-10-21T08:59:30Z",
      // Spec 025: the node agent's link and its host's facts.
      link: { mode: "ws", since: "2026-10-21T08:00:00Z", agent_version: "0.4.0" },
      facts: {
        hostname: "box-1.acme.test",
        os: "linux",
        arch: "x86_64",
        kernel: "6.1.0-26-amd64",
        distribution: { id: "debian", version: "12", name: "Debian GNU/Linux 12 (bookworm)" },
        cgroup: "v2",
        systemd: true,
        engine: { name: "docker", version: "27.1.1", api_version: "1.46", rootless: false },
        cpus: 8,
        memory_mib: 16_384,
        disks: [{ mount: "/", fs: "ext4", size_mib: 40_960, free_mib: 12_288 }],
        addresses: { public_v4: ["203.0.113.7"] },
        virtualization: "kvm",
      },
      // Spec 025: identity, host findings, labels, roles and the agent's channel.
      identity: { certified: true, certificate_until: "2026-12-13T00:00:00Z", revoked_at: null },
      findings: [
        {
          probe: "disk",
          status: "warn",
          since: "2026-10-21T08:30:00Z",
          detail: { free_mib: 4_096 },
        },
      ],
      labels: { tier: "prod" },
      roles: ["run"],
      agent: { channel: "stable", pin: null },
    },
  ],
  // The server page's Containers section (spec 026): what its agent finds on the host.
  "/v1/compute/servers/srv_1/inventory": {
    server: "srv_1",
    scanned_at_ms: 1_792_569_600_000,
    truncated: false,
    containers: [
      {
        key: "container:res-web-0",
        name: "res-web-0",
        state: "running",
        managed: true,
        attrs: {
          image: "ghcr.io/acme/shop@sha256:abc",
          labels: { "ever.resource": "web", "ever.process": "web" },
        },
      },
      {
        key: "container:my-db",
        name: "my-db",
        state: "running",
        managed: false,
        attrs: { image: "postgres:16" },
      },
    ],
    stacks: [],
    volumes: [{ key: "volume:pg", name: "pg", state: "unknown", managed: false, attrs: {} }],
    networks: [],
    images: [
      {
        id: "sha256:abc",
        references: ["ghcr.io/acme/shop@sha256:abc"],
        created_s: 1_792_560_000,
        size_bytes: 150_000_000,
        used_by: ["res-web-0"],
        kept: true,
        managed: true,
      },
    ],
  },
  "/v1/compute/servers/srv_1/link-history?limit=20": {
    server: "srv_1",
    events: [
      {
        event: "up",
        mode: "ws",
        reason: "certificate",
        boot: "b2",
        agent_version: "0.4.0",
        at: "2026-10-21T08:00:00Z",
      },
      {
        event: "down",
        mode: null,
        reason: "bye: shutdown",
        boot: "b1",
        agent_version: null,
        at: "2026-10-21T07:59:00Z",
      },
    ],
  },
  "/v1/compute/servers/srv_1/ssh": { server: "srv_1", ssh: null, has_key: false },
  // Spec 021: the apps catalogue, one live app with an address and one announced.
  "/v1/apps": [
    {
      id: "acme-shop",
      name: "Acme Shop",
      description: "An example shop.",
      repo: "acme/shop",
      license: "Apache-2.0",
      modes: ["global"],
      catalog: {
        title: "Acme Shop",
        tagline: "Everyday goods, delivered to your door.",
        icon: "shopping-bag",
        category: "shopping",
        status: "live",
      },
      status: "live",
      url: "https://shop.example.test",
      source: "directory",
    },
    {
      id: "stats",
      name: "Stats",
      description: "Usage statistics.",
      repo: "acme/stats",
      license: "AGPL-3.0-only",
      modes: ["global"],
      catalog: {
        title: "Stats",
        tagline: "See how your apps are used.",
        icon: "chart-line",
        category: "analytics",
        status: "soon",
      },
      status: "soon",
      url: null,
      source: "registered",
    },
  ],
  "/v1/compute/clouds": [
    {
      id: "digitalocean",
      name: "DigitalOcean",
      managed: false,
      connected: false,
      sizes: [
        {
          key: "small",
          name: "Small",
          millicpu: 1000,
          memory_mib: 1024,
          monthly_minor: 600,
          slug: "s-1vcpu-1gb",
        },
      ],
      regions: [{ key: "nyc3", name: "New York" }],
    },
  ],
  "/v1/compute/projects": [{ slug: "acme-site", name: "Acme Site", runner, sandbox }],
  // Spec 024: the team's own server as a node target, and one offered to it.
  "/v1/compute/targets?scope=all": [
    {
      id: "tgt_srv1",
      scope: "workspace",
      kind: "node",
      name: "box-1",
      labels: { "ever.server": "srv_1" },
      health: "healthy",
      health_at: "2026-10-21T08:59:30Z",
      capabilities: {
        arch: ["x86_64"],
        protocols: { tcp: true, udp: true, http: true },
        public_ingress: true,
        volumes: "local",
        max_replicas: 20,
        logs: true,
        exec: true,
        metrics: true,
        regions: ["eu-central"],
      },
      capacity: {},
      created_at: "2026-10-01T00:00:00Z",
    },
    {
      id: "tgt_shared1",
      scope: "platform",
      kind: "kubernetes",
      name: "shared-eu",
      labels: {},
      health: "healthy",
      health_at: "2026-10-21T08:59:30Z",
      capabilities: { arch: ["x86_64", "arm64"], regions: ["eu-west"] },
      capacity: {},
      created_at: "2026-10-01T00:00:00Z",
      offer: { isolation_level: "hardened", dedicated: false },
    },
  ],
  "/v1/compute/placement-policies": {
    policy: {
      version: 2,
      allowed_target_kinds: null,
      allowed_regions: ["eu-central", "eu-west"],
      min_isolation: "hardened",
      max_hourly_cost_micro_usd: null,
      created_at: "2026-10-20T09:00:00Z",
    },
    versions: [
      {
        version: 2,
        allowed_target_kinds: null,
        allowed_regions: ["eu-central", "eu-west"],
        min_isolation: "hardened",
        max_hourly_cost_micro_usd: null,
        created_at: "2026-10-20T09:00:00Z",
      },
      {
        version: 1,
        allowed_target_kinds: null,
        allowed_regions: null,
        min_isolation: null,
        max_hourly_cost_micro_usd: null,
        created_at: "2026-10-01T09:00:00Z",
      },
    ],
  },
  "/v1/notifications": [
    {
      id: "ntf_1",
      kind: "deployment.ready",
      title: "Deploy finished",
      body: "acme-site is live",
      href: "/projects/acme-site/deployments",
      workspace_id: "ws_1",
      read: false,
      created_at: "2026-10-21T08:55:00Z",
    },
  ],
  "/v1/notifications/count": { unread: 1 },
  "/v1/search?q=acme&limit=50": {
    q: "acme",
    results: [
      {
        kind: "project",
        id: "prj_2",
        title: "Acme Site",
        subtitle: "acme/site",
        href: "/projects/acme-site",
      },
    ],
  },
  "/v1/cli/device?code=ABCD-EFGH": {
    user_code: "ABCD-EFGH",
    scopes: ["project:read"],
    permissions: ["projects:read"],
    status: "pending",
    expires_at: tomorrow,
  },
  "/v1/admin/me": {
    staff: true,
    scopes: [
      "admin:read",
      "admin:staff",
      "admin:flags",
      "admin:billing",
      "admin:abuse",
      "admin:apps",
    ],
    totp: "enabled",
    elevated_until: tomorrow,
  },
  "/v1/admin/accounts?q=": [
    {
      id: "acc_dana",
      name: "Dana Lee",
      email: "dana@acme.test",
      workspaces: 2,
      created_at: "2026-09-01T10:00:00Z",
      deleted_at: null,
    },
  ],
  "/v1/admin/workspaces": [
    {
      id: "ws_1",
      slug: "acme",
      name: "Acme",
      personal: false,
      owner_email: "owner@acme.test",
      members: 3,
      created_at: "2026-09-01T10:00:00Z",
      deleted_at: null,
    },
  ],
  "/v1/admin/audit": [
    {
      id: "aud_2",
      at: "2026-10-20T09:00:00Z",
      workspace_id: "ws_1",
      actor: { kind: "account", account: "acc_dana", session: "ses_1" },
      action: "project.created",
      target: "prj_2",
      data: {},
    },
  ],
  "/v1/admin/staff": [
    {
      account_id: "acc_1",
      email: "staff@acme.test",
      scopes: ["admin:read"],
      totp: true,
      since: "2026-09-01T10:00:00Z",
    },
  ],
  "/v1/flags/admin": [
    {
      key: "beta-banner",
      description: "Shows the beta banner",
      enabled: true,
      rollout: 50,
      accounts: [],
      workspaces: [],
    },
  ],
  "/v1/contact/leads": [
    {
      id: "lead_1",
      reason: "sales",
      name: "Jo Park",
      email: "jo@corp.test",
      company: "Corp",
      employees: 200,
      servers: 10,
      kubernetes: true,
      message: "We run 10 servers.",
      created_at: "2026-10-20T09:00:00Z",
    },
  ],
  "/v1/analytics/summary": [
    { day: "2026-10-20", name: "page_view", count: 42, accounts: 5, workspaces: 2 },
  ],
  "/v1/account/sessions": [
    {
      id: "ses_1",
      method: "email",
      user_agent: "Mozilla/5.0 (Windows NT 10.0) Chrome/130.0",
      ip: "203.0.113.7",
      created_at: "2026-10-20T09:00:00Z",
      last_seen_at: "2026-10-21T08:00:00Z",
      current: true,
    },
    {
      id: "ses_2",
      method: "sso:ssc_1",
      scope_workspace_id: "ws_1",
      user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) Safari/605.1.15",
      ip: "203.0.113.8",
      created_at: "2026-10-21T07:00:00Z",
      last_seen_at: "2026-10-21T07:30:00Z",
      current: false,
    },
  ],
  "/v1/account/identities": [
    { id: "idn_1", provider: "github", label: "dana-gh", created_at: "2026-10-01T09:00:00Z" },
  ],
  "/v1/account/api-keys": [
    {
      id: "key_1",
      name: "ci",
      prefix: "abcd1234",
      workspace_id: "ws_1",
      scopes: [],
      created_at: "2026-10-01T09:00:00Z",
      last_used_at: null,
      expires_at: null,
    },
  ],
  "/v1/account/api-keys/scopes": { grantable: ["projects:read"] },
  "/v1/deployments": { items: [deployment], nextCursor: null },
  "/v1/deployments/current": [
    { env: "production", current: deployment, latest: deployment, rolledBack: false },
    {
      env: "preview",
      ref: "branch:feature/new-header",
      current: { ...deployment, env: "preview", ref: "branch:feature/new-header" },
      latest: { ...deployment, env: "preview", ref: "branch:feature/new-header" },
      rolledBack: false,
    },
  ],
  "/v1/deployments/dpl_1": deployment,
  // The resource model (spec 022): a project's environments and resources.
  "/v1/resources/environments?project=acme-site": [
    environment("env_01JC0000000000000000000001", "production", "production", true),
    environment("env_01JC0000000000000000000002", "preview", "preview", false),
    environment("env_01JC0000000000000000000003", "development", "development", false),
    environment("env_01JC0000000000000000000004", "staging", "custom", false),
  ],
  "/v1/resources/kinds": [
    { id: "app", data_bearing: false, provisional: false },
    { id: "database", data_bearing: true, provisional: true },
    { id: "zero-site", data_bearing: false, provisional: false },
    // An adopted thing (spec 080): runs where it was found, never placed or released.
    { id: "adopted", data_bearing: false, provisional: false, managed_elsewhere: true },
  ],
  "/v1/resources?project=acme-site": [
    {
      id: "res_01JC0000000000000000000001",
      project_id: "prj_1",
      environment_id: "env_01JC0000000000000000000001",
      environment: "production",
      kind: "app",
      name: "web",
      spec: { image: "ghcr.io/acme/shop:1.4" },
      spec_version: 1,
      placement: null,
      status: { phase: "pending-target" },
      generation: 2,
      observed_generation: 0,
      converging: true,
      labels: { team: "web", "ever.manifest": "shop" },
      prevent_destroy: false,
      created_at: "2026-11-07T09:00:00Z",
      updated_at: "2026-11-07T09:30:00Z",
    },
  ],
  "/v1/domains": [domain],
  "/v1/domains/project/acme-site": [domain],
  "/v1/tasks": [task],
  // A build's sheet (the keyboard check opens it).
  "/v1/tasks/tsk_1": task,
  "/v1/logs": logs,
  // The degraded filter, as the logs page asks for it.
  "/v1/logs?degraded=true&limit=100": { items: [degradedLog], nextCursor: null },
  "/v1/logs?degraded=false&limit=100": { items: [cleanLog], nextCursor: null },
  "/v1/logs?project=acme-site&degraded=true&limit=100": { items: [degradedLog], nextCursor: null },
  "/v1/surfaces/pages": {
    state: "ok",
    pages: [
      { id: "home", title: "Home", route: "/", tier: "live", nav: { order: 1 }, plugin: null },
    ],
  },
  "/v1/surfaces/view": {
    state: "ok",
    view: {
      route: "/",
      title: "Overview",
      tier: "live",
      nodes: [
        { kind: "heading", level: 2, text: "Welcome" },
        { kind: "text", text: "The site at a glance." },
        { kind: "metric", label: "Visitors", value: 1200 },
        { kind: "badge", tone: "ok", text: "Live" },
        { kind: "alert", tone: "info", title: "Renders on push", body: "Content revalidates." },
        {
          kind: "section",
          title: "Pages",
          description: "What the site serves.",
          body: [
            {
              kind: "table",
              // The last column has no label (an actions column): it must still be named.
              columns: [
                { key: "page", label: "Page" },
                { key: "views", label: "Views" },
                { key: "open", label: "" },
              ],
              rows: [{ page: "/pricing", views: 640, open: "Open" }],
            },
          ],
        },
        {
          kind: "card",
          title: "Settings",
          body: [
            { kind: "field", label: "Region", value: "eu-west" },
            { kind: "detail-list", rows: [{ label: "Branch", value: "main" }] },
            { kind: "key-value", rows: [{ key: "API_URL", value: "https://api.acme.test" }] },
          ],
        },
        { kind: "list", items: [{ kind: "text", text: "Ships on push" }] },
        { kind: "link", href: "/projects/acme-site/logs", label: "Logs" },
        // The rest of the kit's node kinds, so every one is judged.
        {
          kind: "nav",
          items: [
            { href: "/", label: "Home", active: true },
            { href: "/pricing", label: "Pricing", active: false, group: "Site" },
          ],
        },
        {
          kind: "grid",
          columns: 2,
          items: [
            { kind: "status-badge", status: "active", label: "Active" },
            { kind: "metric", label: "Errors", value: 0, delta: { value: 2, direction: "down" } },
          ],
        },
        { kind: "action", label: "Pricing", route: "/pricing" },
        {
          kind: "button-link",
          label: "Open the site",
          href: "https://one-acme-site.ever.app",
          variant: "outline",
          external: true,
        },
        { kind: "console-mount", projectName: "Acme Site" },
        { kind: "console-v2-panel", panel: "plan", data: { steps: 3, state: "ready" } },
        {
          kind: "connection-panel",
          scope: "project",
          connection: { provider: "postgres", database: "site" },
          affordances: ["read rows"],
        },
        { kind: "log-stream", streamId: "app" },
      ],
    },
  },
  "/v1/console/sessions": [
    {
      id: "cs_1",
      project_slug: "acme-site",
      runner: "docker",
      state: "ended",
      ended_reason: "exited",
      created_at: "2026-10-20T09:00:00Z",
    },
  ],
  "/v1/hello/greetings": [{ id: 1, name: "Ada", created_at: "2026-10-20T09:00:00Z" }],
  "/v1/programs?limit=50": [program],
  "/v1/programs?limit=50&status=failed": [],
  // The header's activity centre on every page: what runs or waits, and the last finished.
  "/v1/programs?status=active&limit=50": [program],
  "/v1/programs?limit=40": [
    {
      ...program,
      id: "prg_02",
      kind: "deployments.rollout",
      subject: "res_01JC0000000000000000000001",
      label: "wait_healthy",
      status: "succeeded",
      wait_reason: null,
      last_error: null,
      signals: [],
      ended_at: "2026-11-09T09:05:00Z",
    },
  ],
  "/v1/programs/prg_01": program,
  "/v1/programs/prg_01/events": [
    {
      seq: 0,
      label: "start",
      kind: "started",
      status: "running",
      attempt: 0,
      message: null,
      started_at: null,
      at: "2026-11-09T09:00:00Z",
    },
    {
      seq: 0,
      label: "start",
      kind: "human",
      status: "waiting",
      attempt: 1,
      message: "wave back to ada",
      started_at: "2026-11-09T09:00:01Z",
      at: "2026-11-09T09:00:01Z",
    },
  ],
  "/v1/sso-oidc/teams/current": ssoTeam,
  "/v1/sso-oidc/teams/current/identities": [
    {
      account_id: "acc_1",
      name: "Ana Lopez",
      email: "ana@example.com",
      via: "session",
      linked_at: "2026-10-20T11:00:00Z",
      removed: false,
    },
    {
      account_id: "acc_dana",
      name: "Dana Lee",
      email: "dana@acme.test",
      via: "jit",
      linked_at: "2026-10-20T12:00:00Z",
      removed: false,
    },
    // An account with no name or address on file, which has since left the team.
    {
      account_id: "acc_kim",
      name: "",
      email: null,
      via: "invitation",
      linked_at: "2026-10-19T12:00:00Z",
      removed: true,
    },
  ],
  // Nothing is required until a test says so.
  "/v1/sso-oidc/required?team=current": new Answer(204),
  "/v1/sso-oidc/mine": [
    {
      config_id: "ssc_1",
      workspace_id: "ws_1",
      team_name: "Acme",
      label: "Acme SSO",
      linked_at: "2026-10-20T11:00:00Z",
    },
  ],
};
// One resource's page (spec 046): the environment's list it resolves the name in, its releases,
// the newest operation on it, and the targets its Settings tab offers.
const WEB = "res_01JC0000000000000000000001";
fixtures["/v1/resources?project=acme-site&environment=production"] =
  fixtures["/v1/resources?project=acme-site"];
// The team Overview reads each project's resources for its counts (careers has none).
fixtures["/v1/resources?project=careers"] = [];
// A resource's bindings (spec H06).
fixtures["/v1/actions/domains.bindings"] = [
  {
    id: "bnd_01",
    host: "shop.acme.com",
    path: "/",
    environment_id: "env_01",
    resource_id: "res_01JC0000000000000000000001",
    route: "web",
  },
];
// Automatic DNS and the team's certificates (spec H06).
fixtures["/v1/actions/domains.dns-providers"] = [
  {
    id: "dnp_01",
    provider: "cloudflare",
    zone: "acme.test",
    status: "connected",
    last_error: null,
    synced_at: "2026-11-30T09:00:00Z",
  },
];
fixtures["/v1/actions/domains.dns-records"] = [
  {
    id: "dnp_01-01",
    name: "www.acme.test",
    type: "A",
    value: "203.0.113.10",
    purpose: "address",
    state: "conflict",
    foreign_value: "198.51.100.7",
    replace_confirmed: false,
    last_error: null,
  },
];
fixtures["/v1/actions/domains.certificates"] = [
  {
    id: "crt_01",
    host: "www.acme.test",
    source: "one-dns01",
    not_after: "2027-02-28T00:00:00Z",
    issuer: "R11",
  },
  {
    id: "crt_02",
    host: "shop.acme.test",
    source: "uploaded",
    not_after: "2027-06-30T00:00:00Z",
    issuer: "Acme CA",
  },
];
// The resource's routes and the hosts they answer (`domains.routes`, spec H06).
fixtures["/v1/actions/domains.routes"] = [
  {
    route: "web",
    path: "/",
    generated: "one-web-acme-site.ever.app",
    bound: ["shop.acme.com"],
    refused: [{ host: "old.acme.com", reason: "the domain is not verified" }],
    maintenance: null,
  },
  {
    route: "api",
    path: "/api",
    generated: "one-web-acme-site.ever.app",
    bound: [],
    refused: [],
    maintenance: { message: "Back at noon", set_by: "acc_01", set_at: "2026-11-30T10:00:00Z" },
  },
];
// An app project (spec 022): no repository; its overview is cards from the other plugins.
const shop = {
  ...site,
  id: "prj_3",
  slug: "shop",
  name: "shop",
  kind: "app",
  provider: "",
  owner: "",
  repo: "",
  branch: "",
  seeded_from: "app",
  deploy_target: null,
};
fixtures["/v1/projects/shop"] = shop;
fixtures["/v1/projects/shop/events"] = [];
fixtures["/v1/resources/environments?project=shop"] =
  fixtures["/v1/resources/environments?project=acme-site"];
fixtures["/v1/resources?project=shop"] = fixtures["/v1/resources?project=acme-site"];
fixtures["/v1/domains/project/shop"] = [];
// Git connections and a resource's source (spec 029).
fixtures["/v1/sources/connections"] = [
  {
    id: "con_01JC0000000000000000000001",
    host: "github",
    kind: "token",
    label: "acme on GitHub",
    external_ref: null,
    login: "acme-bot",
    base_url: null,
    internal_url: null,
    host_key_fingerprint: null,
    status: "ok",
    created_by: "acc_1",
    created_at: "2026-11-08T09:00:00Z",
  },
];
// A team's own GitHub App (spec 029 decision 7).
fixtures["/v1/sources/apps"] = [
  {
    id: "happ_01JC0000000000000000000001",
    host: "github",
    status: "ready",
    web_base: "https://github.com",
    api_base: "https://api.github.com",
    organization: "acme",
    external_id: "987654",
    slug: "acme-ever-one",
    name: "Acme Ever One",
    owner: "acme",
    html_url: "https://github.com/apps/acme-ever-one",
    client_id: "Iv1.0000",
    created_by: "acc_1",
    created_at: "2026-11-14T09:00:00Z",
    install_url: "https://github.com/apps/acme-ever-one/installations/new",
  },
];
fixtures["/v1/sources/connections/con_01JC0000000000000000000001/repos"] = [
  {
    owner: "acme",
    name: "shop",
    external_id: "42",
    default_branch: "main",
    private: true,
    html_url: "https://github.com/acme/shop",
  },
];
fixtures[`/v1/sources/resources/${WEB}`] = {
  resource_id: WEB,
  connection: {
    id: "con_01JC0000000000000000000001",
    host: "github",
    label: "acme on GitHub",
    status: "ok",
  },
  repo: "acme/shop",
  ref: { branch: "main" },
  root_dir: null,
  watch_paths: null,
  skip_markers: true,
  auto: "push",
  last_seen_commit: "9fceb02d0ae598e95dc970b74767f19372d61af8",
  last_event_at: "2026-11-08T10:00:00Z",
  head: "9fceb02d0ae598e95dc970b74767f19372d61af8",
  health: "ok",
  health_reason: null,
  delivery: "webhook",
  delivery_reason: null,
  next_poll_at: null,
  webhook: { state: "active", reason: null, failed_deliveries: 0, last_delivery_at: null },
  clone: { narrowed: true, credential: "deploy_key", warning: null },
};
// The header's environment picker reads a project's environments when it is reached for.
fixtures["/v1/resources/environments?project=careers"] =
  fixtures["/v1/resources/environments?project=acme-site"];
// The Processes tab (spec 026): what its target runs now.
fixtures[`/v1/resources/${WEB}/processes`] = {
  resource: WEB,
  target: { id: "tgt_01JC0000000000000000000001", name: "edge-1", kind: "node" },
  release: "rel_01JC0000000000000000000001",
  processes: [
    {
      name: "web",
      image: "ghcr.io/acme/shop@sha256:abc",
      declared: true,
      replicas: { desired: 2, ready: 2 },
      replacing: null,
      restarts: 1,
      last_exit: { code: 137, reason: "oom-killed" },
      state: "running",
      conditions: [{ kind: "ready", status: true }],
      limits: { cpu_millis: 500, memory_mib: 256 },
    },
  ],
};
fixtures[`/v1/resources/${WEB}/releases`] = [
  {
    id: "rel_01JC0000000000000000000001",
    resource_id: WEB,
    environment_id: "env_01JC0000000000000000000001",
    workload: { processes: [{ name: "web", image: "ghcr.io/acme/shop@sha256:abc" }] },
    workload_hash: "sha256:1f2e3d4c5b6a79880123456789abcdef0123456789abcdef0123456789abcdef",
    config_hash: "sha256:9a8b7c6d5e4f30210123456789abcdef0123456789abcdef0123456789abcdef",
    source: { image: "ghcr.io/acme/shop:1.4" },
    reason: "first deploy",
    created_by: "acc_1",
    created_at: "2026-11-07T09:10:00Z",
    current: true,
  },
];
fixtures[`/v1/programs?subject=${WEB}&limit=1`] = [];
// A resource's pipeline (spec 031): `web`'s first deployment went ready; the second waits for a
// person's approval, and what it changes is the image and one variable.
const REL_1 = "rel_01JC0000000000000000000001";
const REL_2 = "rel_01JC0000000000000000000002";
const rollout = (id: string, release: string, status: string, createdAt: string) => ({
  id,
  projectId: "prj_2",
  project: "acme-site",
  env: "production",
  target: "ever",
  gitRef: null,
  commit: "9fceb02d0ae598e95dc970b74767f19372d61af8",
  renderId: null,
  status,
  provisioning: { status: "not-applicable" },
  source: "console",
  createdAt,
  readyAt: status === "ready" ? createdAt : null,
  resourceId: WEB,
  releaseId: release,
  programId: "prg_01JC0000000000000000000001",
  trigger: "manual",
});
const waiting = {
  ...rollout("dpl_02", REL_2, "waiting_approval", "2026-11-08T09:00:00Z"),
  phases: [
    { label: "release", at: "2026-11-08T09:00:05Z" },
    { label: "approve", at: "2026-11-08T09:00:06Z" },
  ],
  notes: ["A snapshot of the volume data was taken before the switch."],
};
fixtures["/v1/deployments/dpl_02"] = waiting;
fixtures[`/v1/deployments/resources/${WEB}`] = {
  items: [waiting, rollout("dpl_01", REL_1, "ready", "2026-11-07T09:10:00Z")],
  nextCursor: null,
};
fixtures[`/v1/deployments/resources/${WEB}?limit=50`] =
  fixtures[`/v1/deployments/resources/${WEB}`];
fixtures[`/v1/deployments/releases/${REL_1}/diff?to=${REL_2}`] = {
  from: REL_1,
  to: REL_2,
  same_resource: true,
  processes: [
    {
      name: "web",
      change: "changed",
      image: {
        from: { registry: "ghcr.io", repository: "acme/shop", tag: "1.4" },
        to: { registry: "ghcr.io", repository: "acme/shop", tag: "1.5" },
      },
      env: [{ name: "FEATURE_CHECKOUT", change: "added" }],
    },
  ],
  routes: [],
  volumes: [],
  jobs: [],
};
// A project's deploy hooks (spec 031 decision 7): one for CI, one revoked.
fixtures["/v1/deployments/deploy-hooks?project=acme-site"] = [
  {
    id: "dhk_01JC0000000000000000000001",
    label: "GitHub Actions",
    selector: { environment_id: "env_01JC0000000000000000000001" },
    allowed_params: ["ref", "commit", "image"],
    url: "https://one.acme.test/v1/hooks/deploy/dhk_01JC0000000000000000000001",
    created_at: "2026-11-07T09:00:00Z",
    last_used_at: "2026-11-08T08:00:00Z",
    revoked_at: null,
  },
  {
    id: "dhk_01JC0000000000000000000002",
    label: "Old pipeline",
    selector: { resource_ids: [WEB] },
    allowed_params: ["commit"],
    url: "https://one.acme.test/v1/hooks/deploy/dhk_01JC0000000000000000000002",
    created_at: "2026-11-01T09:00:00Z",
    last_used_at: null,
    revoked_at: "2026-11-05T09:00:00Z",
  },
];
fixtures["/v1/compute/targets"] = [
  {
    id: "tgt_01JC0000000000000000000001",
    scope: "workspace",
    kind: "node",
    name: "edge-1",
    health: "healthy",
  },
];
// An environment with no approval rule: the rule's route answers 404.
fixtures["/v1/approvals/rules/env_none"] = new Answer(404, {
  type: "urn:ever-one:not-found",
  title: "Not found",
  status: 404,
  detail: "approval rule",
});
fixtures["/v1/resources/res_missing"] = new Answer(404, {
  type: "urn:ever-one:not-found",
  title: "Not found",
  status: 404,
  detail: "no such resource",
});
// Deploy flows (spec 083), as `GET /v1/deploy-flow/flows/{flow}` answers them: one deploying, one
// deployed, one that deployed nothing, one whose deploy failed (with its diagnosis), and one the
// session may not read.
const flowStep = (seq: number, op: string, state: string, over: Record<string, unknown> = {}) => ({
  seq,
  op,
  subject: "shop",
  state,
  object: null,
  detail: {},
  error: null,
  started_at: null,
  finished_at: null,
  ...over,
});
const deployFlow = (id: string, over: Record<string, unknown>) => ({
  id,
  status: "applying",
  surface: "console",
  created_by: "acc_1",
  created_at: "2026-11-15T10:00:00Z",
  updated_at: "2026-11-15T10:00:05Z",
  finished_at: null,
  input: { detect: { repository: "fake:acme/shop" }, choices: {} },
  detection: { found: true, kind: "app", source: { host: "fake", repo: "acme/shop" } },
  findings: [],
  plan: { names: { project: "shop", environment: "production", resource: "shop" } },
  plan_hash: "0".repeat(64),
  program: "prg_1",
  result: null,
  diagnosis: null,
  steps: [
    flowStep(1, "create_project", "done", { object: "prj_1" }),
    flowStep(2, "create_resource", "done", { object: "res_1" }),
    flowStep(3, "deploy", "running"),
  ],
  ...over,
});
fixtures["/v1/deploy-flow/flows/dfl_running"] = deployFlow("dfl_running", {});
// The Overview's getting-started entry is done once a flow has succeeded: none has here.
fixtures["/v1/deploy-flow/flows?status=succeeded&limit=1"] = { flows: [], next: null };
// The Git hosts that search public repositories (`deploy-flow.search_hosts`): one here, so the
// repository step offers no host select.
fixtures["/v1/deploy-flow/search/hosts"] = { hosts: [{ id: "fake", label: "Fake Git" }] };
fixtures["/v1/deploy-flow/flows/dfl_deployed"] = deployFlow("dfl_deployed", {
  status: "succeeded",
  finished_at: "2026-11-15T10:02:00Z",
  steps: [
    flowStep(1, "create_project", "done", { object: "prj_1" }),
    flowStep(2, "create_resource", "done", { object: "res_1" }),
    flowStep(3, "deploy", "done", { object: "dpl_1" }),
  ],
  result: {
    project: "shop",
    environment: "production",
    resource: "res_1",
    deployment: "dpl_1",
    commit: "c2c2c2c2c2c2c2c2c2c2",
    address: "https://shop.example.com",
    address_reason: null,
  },
});
fixtures["/v1/deploy-flow/flows/dfl_nothing"] = deployFlow("dfl_nothing", {
  status: "succeeded",
  finished_at: "2026-11-15T10:01:00Z",
  steps: [
    flowStep(1, "create_project", "done", { object: "prj_1" }),
    flowStep(2, "create_resource", "done", { object: "res_1" }),
  ],
  result: {
    project: "shop",
    resource: "res_1",
    deployment: null,
    address: null,
    address_reason: "builder_unavailable",
  },
});
fixtures["/v1/deploy-flow/flows/dfl_failed"] = deployFlow("dfl_failed", {
  status: "failed",
  finished_at: "2026-11-15T10:03:00Z",
  steps: [
    flowStep(1, "create_project", "done", { object: "prj_1" }),
    flowStep(2, "create_resource", "done", { object: "res_1" }),
    flowStep(3, "deploy", "failed", { error: "the app exited with code 1" }),
  ],
  diagnosis: {
    step: "deploy",
    deployment: "dpl_1",
    cause: "DATABASE_URL is not set",
    fix: "Set DATABASE_URL on the app, then deploy again.",
    next: "fix_variable",
    explainer: "deploy-flow",
  },
});
fixtures["/v1/deploy-flow/flows/dfl_hidden"] = new Answer(403, {
  type: "urn:ever-one:forbidden",
  title: "Forbidden",
  status: 403,
  detail: "missing permission deploy-flow:read",
});
// The platform sign-in gate (spec H06 decision 4a): the visitor is not a member of the team the
// app belongs to, so One gives no way back to the app's host and the page says why.
fixtures["/v1/domains/forward-auth/start"] = new Answer(403, {
  type: "urn:ever-one:forbidden",
  title: "Forbidden",
  status: 403,
  detail: "you are not a member of the team this app belongs to",
});
// Connected accounts (spec 081): the fake provider, one account connected with it, and one import
// planned from it (a variable without a value, a domain to move).
fixtures["/v1/accounts/providers"] = {
  providers: [
    {
      id: "fake",
      title: "Fake provider",
      family: "cloud",
      source_kind: "account.fake",
      methods: [
        {
          method: "token",
          fields: [
            { name: "token", label: "API token", secret: true, multiline: false, help: "" },
            { name: "account", label: "Account", secret: false, multiline: false, help: "" },
          ],
          scopes: "read on every list",
        },
      ],
      kinds: ["cloud.server", "app.project"],
      rate_budget: 5000,
    },
  ],
};
fixtures["/v1/accounts"] = {
  accounts: [
    {
      id: "acc_c1",
      provider: "fake",
      source_kind: "account.fake",
      family: "cloud",
      name: "Acme prod",
      method: "token",
      credential: { backend: "ever", fields: ["token", "account"], erased_at: null },
      external_id: "ext-1",
      external_name: "acme",
      kinds_readable: ["cloud.server", "app.project"],
      kinds_missing: [],
      state: "ok",
      last_error: null,
      verified_at: "2026-11-22T10:00:00Z",
    },
  ],
  next: null,
};
fixtures["/v1/accounts/imports/aim_1"] = {
  id: "aim_1",
  connection: "acc_c1",
  source_kind: "account_item",
  item_key: "app.project:web",
  file_name: null,
  project: "web",
  state: "planned",
  flow: null,
  plan_hash: "h1",
  plan: {
    source: { kind: "account_item", connection: "acc_c1", provider: "fake", name: "web" },
    flow_input: { project: "web", repository: "https://example.com/web.git", ref: "main" },
    variables: [{ name: "DATABASE_URL", secret_like: true, has_default: false }],
    findings: [
      { code: "domain.move", level: "warning", subject: "www.acme.test", fix: "point it at One" },
    ],
    unmapped: [],
    deploy_plan: {
      operations: [
        { op: "create_project", subject: "web" },
        { op: "create_resource", subject: "web" },
      ],
      blocked: false,
    },
    blocked: false,
    not_done: [],
    values_copyable: false,
    plan_hash: "h1",
  },
};
// Discovery (spec 080): one fixture place, scanned once, with a stack, its app, an open port and
// one adoption.
const discoveryItem = (key: string, over: Record<string, unknown>) => ({
  id: `dsi_${key.replace(/[^a-z0-9]/g, "")}`,
  source_kind: "fixture",
  source_id: "demo-server",
  key,
  kind: key.split(":")[0],
  name: key.split(":")[1],
  state: "running",
  role: null,
  managed: false,
  attrs: {},
  links: [],
  notes: [],
  first_seen: "2026-11-13T10:00:00Z",
  last_seen: "2026-11-13T10:00:00Z",
  gone_at: null,
  adopted: false,
  adoption: null,
  ...over,
});
fixtures["/v1/discovery/sources"] = {
  sources: [
    {
      kind: "fixture",
      title: "Fixtures",
      id: "demo-server",
      name: "Demo server",
      online: true,
      detail: "fixture small-server",
      listed: true,
      last_scan: {
        id: "scn_1",
        source_kind: "fixture",
        source_id: "demo-server",
        requested_by: "acc_1",
        started_at: "2026-11-13T10:00:00Z",
        finished_at: "2026-11-13T10:00:00Z",
        status: "ok",
        error: null,
        items: 3,
        found: 3,
        changed: 0,
        gone: 0,
        back: 0,
        first_scan: true,
        truncated: false,
      },
    },
  ],
  source_kinds: [{ kind: "fixture", title: "Fixtures" }],
  unavailable: [],
  kinds: [
    {
      id: "container",
      title: "Container",
      plural: "Containers",
      description: "A container of the server's container engine.",
      adoptable: true,
      verbs: ["status", "logs", "start", "stop", "restart", "exec"],
      summary: ["image", "ports"],
    },
    {
      id: "stack",
      title: "Stack",
      plural: "Stacks",
      description: "Containers that were started together from one Compose file.",
      adoptable: true,
      verbs: ["status", "logs", "start", "stop", "restart"],
      summary: ["services", "working_dir"],
    },
    {
      id: "listener",
      title: "Open port",
      plural: "Open ports",
      description: "A socket something on the server listens on.",
      adoptable: false,
      verbs: [],
      summary: ["address", "port", "scope"],
    },
  ],
};
fixtures["/v1/discovery/items"] = {
  items: [
    discoveryItem("container:shop-app-1", {
      role: { class: "app", product: "shop", version: "1.4.2", confidence: 90 },
      attrs: { image: "ghcr.io/example/shop:1.4.2", ports: [{ host: 8080, container: 8080 }] },
      links: [{ rel: "part_of", to: "stack:shop" }],
      adopted: true,
      adoption: { id: "adp_1", via: "includes" },
    }),
    discoveryItem("stack:shop", {
      attrs: { services: ["app"], working_dir: "/srv/shop" },
      adopted: true,
      adoption: { id: "adp_1", via: null },
    }),
    discoveryItem("listener:tcp/*:443", {
      name: "*:443",
      state: "unknown",
      attrs: { address: "*", port: 443, scope: "any" },
      notes: [{ code: "port.public", level: "info", data: { port: 443 } }],
    }),
  ],
  next: null,
};
fixtures["/v1/discovery/adoptions"] = {
  adoptions: [
    {
      id: "adp_1",
      item: "dsi_stackshop",
      source_kind: "fixture",
      source_id: "demo-server",
      key: "stack:shop",
      resource: null,
      name: "shop",
      project: null,
      environment: null,
      verbs: ["status", "logs", "restart"],
      effect: "none",
      includes: ["container:shop-app-1"],
      adopted_by: "acc_1",
      adopted_at: "2026-11-13T10:05:00Z",
      active: true,
      released_at: null,
      released_by: null,
    },
  ],
  next: null,
};

// The place's scans (its History tab): the one in the places list.
fixtures["/v1/discovery/scans?source=fixture%3Ademo-server&limit=30"] = {
  scans: [
    (fixtures["/v1/discovery/sources"] as { sources: { last_scan: unknown }[] }).sources[0]
      ?.last_scan,
  ],
  next: null,
};
// An adopted thing's resource page (spec 080): the stack above became the resource `shop` of kind
// `adopted`; its tab reads the adoption by resource, the item and the place.
const adoptedShop = {
  id: "res_adopted_shop",
  project_id: "prj_1",
  environment_id: "env_prod",
  environment: "production",
  kind: "adopted",
  name: "shop",
  spec: { source_kind: "fixture", source_id: "demo-server", item_key: "stack:shop" },
  spec_version: 1,
  placement: null,
  status: { phase: "pending-target" },
  generation: 1,
  observed_generation: 1,
  converging: false,
  labels: { "ever.runs-on": "Demo server" },
  prevent_destroy: false,
  created_at: "2026-11-13T10:05:00Z",
  updated_at: "2026-11-13T10:05:00Z",
};
const adoptedPage: Record<string, unknown> = {
  // The tab is for people who may read what was found (and these may operate it).
  "/v1/auth/me": {
    ...me,
    workspace: {
      ...me.workspace,
      permissions: [...me.workspace.permissions, "discovery:read", "discovery:operate"],
    },
  },
  "/v1/resources?project=acme-site&environment=production": [adoptedShop],
  "/v1/discovery/adoptions?resource=res_adopted_shop&limit=1": {
    adoptions: [
      {
        ...(fixtures["/v1/discovery/adoptions"] as { adoptions: Record<string, unknown>[] })
          .adoptions[0],
        resource: "res_adopted_shop",
        project: "acme-site",
        environment: "production",
      },
    ],
    next: null,
  },
  "/v1/discovery/items/dsi_stackshop": {
    ...discoveryItem("stack:shop", {
      attrs: { services: ["app"], working_dir: "/srv/shop" },
      adopted: true,
      adoption: { id: "adp_1", via: null },
    }),
    history: [
      { kind: "found", changed: [], first_scan: true, scan: "scn_1", at: "2026-11-13T10:00:00Z" },
    ],
    adoptions: [],
  },
};

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": status < 400 ? "application/json" : "application/problem+json" },
  });
// What the tests reach: the fixtures (a test may swap some), every request no fixture answered
// (a page judged while a section of it shows an error proves little), and the session switch.
export const adoptedShopResource = adoptedShop;
export const stub = {
  fixtures,
  unmatched: [] as string[],
  signedOut: false,
  Answer,
  me,
  team,
  ssoTeam,
  ssoRequirement,
  adoptedPage,
};
// Image builds and registries (spec 032): the web app's builds, one built and one running, and
// the workspace's registries (One's own and a GHCR one with a stored credential).
const builtWeb = {
  id: "bld_1",
  resource_id: WEB,
  project_id: "prj_1",
  environment_id: "env_prod",
  ref_key: "main",
  deployment_id: null,
  program_id: "prg_b1",
  strategy: "dockerfile",
  source: { kind: "git", commit: "4f2a9c1e0b7d3a5f6c8e9d0a1b2c3d4e5f607182", ref: "main" },
  fingerprint: "fp_1",
  reused_from: null,
  trust: "trusted",
  executor: "node",
  builder: "tgt_builder",
  platforms: ["linux/amd64"],
  status: "succeeded",
  images: { web: "registry.ever.test/acme/web@sha256:0a1b2c3d4e5f" },
  error: null,
  log_tail: "pushed",
  trigger: "api",
  log_lines: 3,
  log_dropped: 0,
  force_rebuild: false,
  no_cache: false,
  debug: false,
  timeout_secs: 1800,
  parent_id: null,
  signature_ref: "registry.ever.test/acme/web:sha256-0a1b2c3d4e5f.sig",
  sbom_summary: { format: "spdx-json", packages: 212, licences: { MIT: 150 } },
  processes: ["web"],
  created_by: "acc_1",
  created_at: "2026-11-23T10:00:00Z",
  started_at: "2026-11-23T10:00:05Z",
  ended_at: "2026-11-23T10:01:35Z",
};
const runningWeb = {
  ...builtWeb,
  id: "bld_2",
  source: { kind: "git", commit: "9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d", ref: "main" },
  status: "running",
  images: null,
  signature_ref: null,
  sbom_summary: null,
  created_at: "2026-11-23T11:00:00Z",
  started_at: "2026-11-23T11:00:04Z",
  ended_at: null,
};
fixtures["/v1/builds"] = { builds: [runningWeb, builtWeb], next: null };
fixtures[`/v1/builds?resource=${WEB}`] = { builds: [builtWeb], next: null };
fixtures["/v1/builds/bld_1"] = builtWeb;
fixtures["/v1/builds/bld_2"] = runningWeb;
fixtures["/v1/builds/bld_1/logs"] = {
  build: "bld_1",
  status: "succeeded",
  lines: [
    { seq: 1, part: "head", line: "#1 [internal] load build definition from Dockerfile" },
    { seq: 2, part: "head", line: "#9 exporting to image" },
    { seq: 3, part: "head", line: "pushed registry.ever.test/acme/web" },
  ],
  next: 3,
  total: 3,
  dropped: 0,
};
fixtures["/v1/builds/bld_2/logs"] = {
  build: "bld_2",
  status: "running",
  lines: [{ seq: 1, part: "head", line: "#1 [internal] load build definition from Dockerfile" }],
  next: 1,
  total: 1,
  dropped: 0,
};
fixtures["/v1/registry/registries"] = {
  registries: [
    {
      id: "reg_ghcr",
      name: "acme on GHCR",
      builtin: false,
      provider: "oci",
      flavour: "ghcr",
      endpoint: "ghcr.io",
      namespace: "acme",
      username: "acme-bot",
      has_credential: true,
      has_ca_bundle: false,
      default_push: true,
      allow_delete: false,
      created_by: "acc_1",
      created_at: "2026-11-20T09:00:00Z",
      updated_at: "2026-11-20T09:00:00Z",
    },
    {
      id: "reg_builtin",
      name: "Ever One",
      builtin: true,
      provider: "builtin",
      flavour: "builtin",
      endpoint: "registry.ever.test",
      namespace: "acme",
      username: null,
      has_credential: false,
      has_ca_bundle: false,
      default_push: false,
      allow_delete: true,
      created_by: null,
      created_at: "2026-11-01T00:00:00Z",
      updated_at: "2026-11-01T00:00:00Z",
    },
  ],
  providers: ["builtin", "oci"],
};
// Previews (spec 033): a ready pull-request preview and an untrusted one waiting for approval.
const previewReady = {
  id: "prv_1",
  project_id: "prj_1",
  ref_key: "pr:42",
  origin: "pr",
  trust: "trusted",
  status: "ready",
  head_sha: "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
  number: 42,
  created_at: "2026-11-20T09:00:00Z",
  last_deployed_at: "2026-11-20T09:05:00Z",
  expires_at: "2026-12-20T09:00:00Z",
  members: [
    { template: "res_web", instance: "res_web_pr42" },
    { template: "res_db", database: "shared" },
  ],
};
const previewWaiting = {
  ...previewReady,
  id: "prv_2",
  ref_key: "pr:43",
  trust: "untrusted",
  status: "pending_approval",
  head_sha: "f0e1d2c3b4a5968778695a4b3c2d1e0f98765432",
  number: 43,
  last_deployed_at: undefined,
  members: [],
};
fixtures["/v1/previews?project=acme-site"] = { previews: [previewReady, previewWaiting] };
fixtures["/v1/previews/prv_1"] = previewReady;
fixtures["/v1/previews/prv_2"] = previewWaiting;
fixtures["/v1/previews/settings?project=acme-site"] = {
  pull_requests: "on",
  labels: [],
  skip_drafts: true,
  base_branches: [],
  branches: [],
  untrusted: "approve",
  trusted_bots: [],
  access: "platform",
  allow_production_data: false,
  copy_max_gib: 50,
  max_active: 5,
  size: { replicas: 1, cpu_millis: 500, memory_mib: 512 },
  idle_ttl_days: 7,
  max_age_days: 30,
};

// Jobs (spec 040): the web app's scheduled jobs, one that ends well and one that fails, a command
// run once that still goes, and the tasks of the server `srv_1`, whose host tasks are on.
const nightly = {
  id: "job_nightly",
  workspace_id: "ws_1",
  project_id: "prj_1",
  environment_id: "env_prod",
  resource_id: WEB,
  name: "nightly",
  scope: "resource",
  schedule: "0 2 * * *",
  timezone: "Europe/Berlin",
  process: "web",
  command: ["bin/report", "--yesterday"],
  release_id: "rel_1",
  target_id: "tgt_1",
  suspended: false,
  suspend_reason: null,
  suspended_at: null,
  consecutive_failures: 0,
  failing_since: null,
  max_consecutive_failures: 3,
  last_run_id: "jrn_1",
  last_status: "succeeded",
  last_ended_at: "2026-12-01T01:00:30Z",
  updated_at: "2026-12-01T01:00:30Z",
};
const cleanupJob = {
  ...nightly,
  id: "job_cleanup",
  name: "cleanup",
  schedule: "@hourly",
  timezone: null,
  command: ["bin/cleanup"],
  consecutive_failures: 2,
  failing_since: "2026-12-01T09:00:00Z",
  last_run_id: "jrn_2",
  last_status: "failed",
  last_ended_at: "2026-12-01T10:00:04Z",
};
const nightlyRun = {
  id: "jrn_1",
  job_id: "job_nightly",
  workspace_id: "ws_1",
  project_id: "prj_1",
  environment_id: "env_prod",
  resource_id: WEB,
  kind: "user",
  trigger: "schedule",
  attempt: 1,
  process: "web",
  command: ["bin/report", "--yesterday"],
  status: "succeeded",
  exit_code: 0,
  reason: "completed",
  error: null,
  target_id: "tgt_1",
  placement: null,
  release_id: "rel_1",
  tail: "12 reports sent",
  deadline_s: 3600,
  requested_by: null,
  program_id: null,
  started_at: "2026-12-01T01:00:01Z",
  ended_at: "2026-12-01T01:00:30Z",
  created_at: "2026-12-01T01:00:01Z",
};
const cleanupRun = {
  ...nightlyRun,
  id: "jrn_2",
  job_id: "job_cleanup",
  command: ["bin/cleanup"],
  status: "failed",
  exit_code: 2,
  reason: "error",
  error: "The command ended with exit code 2.",
  tail: "cleanup: the disk is read-only",
  started_at: "2026-12-01T10:00:00Z",
  ended_at: "2026-12-01T10:00:04Z",
  created_at: "2026-12-01T10:00:00Z",
};
const migrateRun = {
  ...nightlyRun,
  id: "jrn_3",
  job_id: null,
  trigger: "api",
  command: ["bin/rails", "db:migrate"],
  status: "running",
  exit_code: null,
  reason: null,
  tail: null,
  requested_by: "usr_1",
  program_id: "prg_run",
  started_at: "2026-12-01T11:00:00Z",
  ended_at: null,
  created_at: "2026-12-01T11:00:00Z",
};
const serverTask = (name: string, schedule: string | null, over: Record<string, unknown> = {}) => ({
  ...nightly,
  id: `job_${name.replace(/\W/g, "_")}`,
  resource_id: "tgt_srv1",
  project_id: null,
  environment_id: null,
  name,
  scope: "server-task",
  schedule,
  timezone: null,
  process: null,
  command: [name],
  release_id: null,
  target_id: "tgt_srv1",
  max_consecutive_failures: 0,
  last_run_id: null,
  last_status: null,
  last_ended_at: null,
  ...over,
});
const serverTasks = [
  serverTask("rotate-logs", null, {
    scope: "host-task",
    command: ["sh", "-c", "find /var/log/shop -name '*.log' -mtime +14 -delete"],
  }),
  serverTask("os.updates_check", "0 5 * * 1"),
  serverTask("engine.prune", "30 3 * * *"),
];
fixtures["/v1/jobs"] = { jobs: [...serverTasks, nightly, cleanupJob], next: null };
fixtures["/v1/jobs?state=failing"] = { jobs: [cleanupJob], next: null };
fixtures["/v1/jobs?state=suspended"] = { jobs: [], next: null };
fixtures["/v1/jobs?state=missed"] = { jobs: [], next: null };
fixtures[`/v1/jobs?resource=${WEB}`] = { jobs: [nightly, cleanupJob], next: null };
fixtures[`/v1/jobs/runs?resource=${WEB}`] = {
  runs: [migrateRun, cleanupRun, nightlyRun],
  next: null,
};
fixtures["/v1/jobs/job_nightly"] = {
  ...nightly,
  next: [
    "2026-12-02T01:00:00Z",
    "2026-12-03T01:00:00Z",
    "2026-12-04T01:00:00Z",
    "2026-12-05T01:00:00Z",
    "2026-12-06T01:00:00Z",
  ],
};
fixtures["/v1/jobs/job_nightly/runs"] = { runs: [nightlyRun], next: null };
fixtures["/v1/jobs/job_cleanup"] = { ...cleanupJob, next: ["2026-12-01T11:00:00Z"] };
fixtures["/v1/jobs/job_cleanup/runs"] = { runs: [cleanupRun], next: null };
for (const task of serverTasks) {
  fixtures[`/v1/jobs/${task.id}`] = { ...task, next: [] };
  fixtures[`/v1/jobs/${task.id}/runs`] = { runs: [], next: null };
}
fixtures["/v1/jobs/servers/srv_1/tasks"] = {
  jobs: serverTasks,
  next: null,
  host_tasks: { enabled: true, run_as: "root" },
  server: "tgt_srv1",
};

globalThis.fetch = (async (input: RequestInfo | URL) => {
  const url = new URL(String(input), "http://localhost");
  if (url.pathname === "/v1/auth/me" && stub.signedOut) {
    return json(401, { type: "urn:ever-one:unauthenticated", title: "Sign in", status: 401 });
  }
  const body = fixtures[url.pathname + url.search] ?? fixtures[url.pathname];
  if (body === undefined) stub.unmatched.push(url.pathname + url.search);
  if (body instanceof Answer) {
    return body.status === 204 ? new Response(null, { status: 204 }) : json(body.status, body.body);
  }
  return body === undefined
    ? json(404, { type: "urn:ever-one:not-found", title: "Not found", status: 404, detail: "" })
    : json(200, body);
}) as typeof fetch;
// Live queries open an EventSource; nothing streams in a test.
class QuietEventSource {
  onopen = null;
  onmessage = null;
  onerror = null;
  readyState = 0;
  addEventListener() {}
  removeEventListener() {}
  close() {}
}
(globalThis as unknown as { EventSource: unknown }).EventSource = QuietEventSource;
// jsdom lays nothing out, so it has no element scrolling (the assistant scrolls its thread) and
// nothing sits at any point (axe asks, to tell whether a modal covers the page).
Element.prototype.scrollTo ??= () => {};
document.elementFromPoint ??= () => null;
document.elementsFromPoint ??= () => [];
// Every page is judged as a whole document, which `index.html` gives a language and a title.
document.documentElement.lang = "en";
document.title = "Ever One";
