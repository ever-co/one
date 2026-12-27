// biome-ignore-all lint/suspicious/noTemplateCurlyInString: the plan writes a typed value as ${given} and a reference as ${{ }}, and these are their texts
// A detection and its plan as `POST /v1/deploy-flow/detect` and `/plans` answer them, for the
// deploy screens' tests: a neutral Node app wanting a database, read anonymously.

export const detected = (over: Record<string, unknown> = {}) => ({
  flow: "dfl_1",
  status: "detected",
  detection: {
    found: true,
    kind: "app",
    framework: "express",
    builder: "detect",
    builders: ["detect", "static"],
    source: {
      host: "fake",
      repo: "acme/shop",
      connection: null,
      visibility: "public",
      default_branch: "main",
      ref: "main",
      ref_kind: "branch",
      commit: "c1".repeat(20),
    },
    default_branch: "main",
    branches: ["main", "dev"],
    monorepo: false,
    root: "",
    roots: [{ path: "", runnable: true, framework: "express", language: "node" }],
    plan: { install: "npm ci", start: "node index.js" },
    port: 3000,
    variables: [
      {
        name: "API_TOKEN",
        required: true,
        has_default: false,
        secret_like: true,
        source: "sample",
      },
      { name: "DEBUG", required: false, has_default: true, secret_like: false, source: "sample" },
      {
        name: "DATABASE_URL",
        required: true,
        has_default: false,
        secret_like: true,
        source: "sample",
        provided_by: "database",
      },
    ],
    wants: [{ kind: "database", engine: "postgres", because: ["pg"] }],
    findings: [],
    next_actions: ["set_variable"],
    evidence: [
      { file: "package.json", decided: "kind app: a node manifest", part: "kind" },
      { file: "package.json", decided: "package manager npm", part: "build" },
      { file: "index.js", decided: "port 3000: the app's own listen call", part: "port" },
      { file: ".env.example", decided: "variable names: 3", part: "variables" },
      { file: "package.json", decided: "database postgres: the dependency pg", part: "database" },
      { file: ".nvmrc", decided: "skipped: larger than 262144 bytes" },
    ],
    ...over,
  },
});

/**
 * A flow as `GET /v1/deploy-flow/flows/{flow}` answers it after a plan that detected again: the
 * detection recorded on it, and the detect input it was asked with (`detect`).
 */
export const flowView = (
  answer: { flow: string; detection: unknown } = detected(),
  detect: Record<string, unknown> = {},
) => ({
  id: answer.flow,
  status: "planned",
  surface: "console",
  created_by: "acc_1",
  input: {
    detect: { repository: "https://git.example.com/acme/shop", ...detect },
    choices: {},
  },
  detection: answer.detection,
  steps: [],
});

/**
 * A monorepo read before its directory is picked: several apps, so nothing about any one of them
 * (no variables, commands, port or database), and a blocker that asks for the directory.
 */
export const detectedMonorepo = (roots = ["apps/web", "apps/api"]) =>
  detected({
    kind: null,
    framework: null,
    monorepo: true,
    root: null,
    roots: roots.map((path) => ({ path, runnable: true, framework: "express", language: "node" })),
    plan: {},
    port: null,
    variables: [],
    wants: [],
    findings: [
      {
        code: "detect.several_roots",
        level: "blocker",
        subject: "repository",
        fix: "Several directories can be deployed: pick one.",
        next: "pick_root",
      },
    ],
    next_actions: ["pick_root"],
    evidence: [],
  });

/** The same monorepo detected again for `apps/web`: its own variables, commands, port and database. */
export const detectedWeb = () =>
  detected({
    monorepo: true,
    root: "apps/web",
    roots: detectedMonorepo().detection.roots,
    evidence: [{ file: "apps/web", decided: "root: chosen" }],
  });

/** The same monorepo detected again for `apps/api`: API_TOKEN and the database, and no DEBUG. */
export const detectedApi = () =>
  detected({
    monorepo: true,
    root: "apps/api",
    roots: detectedMonorepo().detection.roots,
    variables: detectedWeb().detection.variables.filter((v) => v.name !== "DEBUG"),
    evidence: [{ file: "apps/api", decided: "root: chosen" }],
  });

const op = (seq: number, kind: string, subject: string, input: Record<string, unknown> = {}) => ({
  seq,
  op: kind,
  subject,
  action: null,
  permission: null,
  input,
  reuse: false,
  after: [],
});

export const planned = (over: Record<string, unknown> = {}) => ({
  version: 1,
  flow: "dfl_1",
  source: { host: "fake", repo: "acme/shop", connection: null, ref: "main", root: "" },
  names: { project: "shop", project_exists: false, environment: "production", resource: "shop" },
  operations: [
    op(1, "ensure_connection", "fake"),
    op(2, "create_project", "shop"),
    op(3, "create_database", "shop-db"),
    op(4, "create_resource", "shop"),
    op(5, "set_variable", "API_TOKEN", { value: "${given}" }),
    op(6, "set_variable", "DATABASE_URL", { value: "${{ shop-db.url }}" }),
    op(7, "deploy", "shop", { source: { kind: "head" } }),
  ],
  skipped: [
    { op: "set_variable", subject: "DEBUG", reason: "app_default" },
    { op: "bind_domain", subject: "generated", reason: "edge_unavailable" },
    { op: "register_trigger", subject: "acme/shop", reason: "no_connection_for_push" },
  ],
  findings: [],
  blocked: false,
  not_done: [
    "copy data from anywhere",
    "change DNS records",
    "delete anything that existed before this flow",
  ],
  next_actions: ["ready"],
  plan_hash: "a".repeat(64),
  ...over,
});

/** A plan whose deploy is skipped: the installation has no builder. */
export const plannedWithoutDeploy = () => {
  const p = planned();
  p.operations = p.operations.filter((o) => o.op !== "deploy");
  p.skipped.push({ op: "deploy", subject: "shop", reason: "builder_unavailable" });
  return p;
};

/** A plan the name check blocks. */
export const plannedBlocked = () =>
  planned({
    blocked: true,
    findings: [
      {
        code: "name.taken",
        level: "blocker",
        subject: "shop",
        fix: "An app named shop exists in production: pick another name.",
        next: "change_name",
        check: "names.free",
      },
    ],
  });
