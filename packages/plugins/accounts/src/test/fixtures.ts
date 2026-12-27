// Answers of the accounts API as the server sends them, for the component tests. Invented: no
// credential here is one.

export const providers = {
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
            { name: "account", label: "Account", secret: false, multiline: false, help: "small" },
          ],
          scopes: "read on every list",
        },
      ],
      kinds: ["cloud.server", "app.project"],
      rate_budget: 5000,
    },
    {
      id: "cloudy",
      title: "A cloud",
      family: "cloud",
      source_kind: "account.cloudy",
      methods: [
        {
          method: "token",
          fields: [
            {
              name: "token",
              label: "API token",
              secret: true,
              multiline: false,
              help: "Read only",
            },
          ],
          scopes: "Read",
        },
        {
          method: "key_pair",
          fields: [
            { name: "key_id", label: "Key id", secret: false, multiline: false, help: "" },
            { name: "private_key", label: "Private key", secret: true, multiline: true, help: "" },
          ],
          scopes: "Read",
        },
      ],
      kinds: ["cloud.server"],
      rate_budget: 3600,
    },
  ],
};

export function connection(over: Record<string, unknown> = {}) {
  return {
    id: "acc_c1",
    provider: "fake",
    source_kind: "account.fake",
    family: "cloud",
    name: "prod",
    method: "token",
    credential: { backend: "ever", fields: ["token", "account"], erased_at: null },
    external_id: "ext-1",
    external_name: "Acme prod",
    kinds_readable: ["cloud.server", "app.project"],
    kinds_missing: [],
    state: "ok",
    last_error: null,
    verified_at: "2026-11-22T10:00:00Z",
    ...over,
  };
}

export function planDoc(over: Record<string, unknown> = {}) {
  return {
    source: {
      kind: "account_item",
      connection: "acc_c1",
      provider: "fake",
      item_key: "app.project:web",
      name: "web",
    },
    flow_input: {
      project: "web",
      repository: "https://example.com/web.git",
      ref: "main",
    },
    variables: [
      { name: "DATABASE_URL", secret_like: true, has_default: false },
      { name: "PORT", secret_like: false, has_default: true },
    ],
    findings: [
      {
        code: "domain.move",
        level: "warning",
        subject: "www.example.com",
        fix: "point it at One",
      },
    ],
    unmapped: [{ feature: "cron", detail: "schedules stay at the platform" }],
    deploy_plan: {
      operations: [
        { op: "create_project", subject: "web" },
        { op: "create_resource", subject: "web" },
        { op: "set_variable", subject: "DATABASE_URL" },
      ],
      blocked: false,
    },
    blocked: false,
    not_done: ["Move the domain yourself"],
    values_copyable: false,
    plan_hash: "h1",
    ...over,
  };
}

export const blocker = {
  code: "build.unknown",
  level: "blocker",
  subject: "build",
  fix: "set the build command",
};

export function importView(over: Record<string, unknown> = {}) {
  return {
    id: "aim_1",
    connection: "acc_c1",
    source_kind: "account_item",
    item_key: "app.project:web",
    file_name: null,
    project: "web",
    state: "planned",
    flow: null,
    plan_hash: "h1",
    plan: planDoc(),
    ...over,
  };
}
