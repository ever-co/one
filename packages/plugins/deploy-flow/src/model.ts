/**
 * The deploy screens' model (spec 083 plan §8, screens 1–3; H62): the detection read as the
 * settings screen shows it, the person's choices as the plan and the create send them, the plan as
 * the review shows it, and the same request as a command line. Pure functions: no request, no
 * storage. A variable's value never passes through here: the choices carry where each value comes
 * from, by name, and the values stay with the screen until the create sends them.
 */
import type { PlanRow } from "@ever-one/ui";
import { list, opWords, reasonWords, record, text } from "./flow";

/** A variable the detection names (never its value). */
export interface Variable {
  name: string;
  required: boolean;
  hasDefault: boolean;
  secretLike: boolean;
  providedBy: string;
}

/** A finding of the detection or the pre-flight checks. */
export interface Finding {
  code: string;
  level: string;
  subject: string;
  fix: string;
  next: string;
}

/** Where a variable's value comes from: typed here, generated, the app's own, the database's. */
export type Source = "given" | "generated" | "default" | "reference" | "unset";

/** The sources' settings page, where the workspace connects a Git host (plan §8, screen 1). */
export const GIT_SETTINGS = "/settings/git";

/** The detect fields a plan may change: it detects again with them (`OVERRIDES` on the server). */
export const DETECT_FIELDS = ["ref", "root", "port", "target", "builder"] as const;

/** The detect fields the flow was detected with, beyond the repository: what a command line gives. */
export interface Asked {
  ref?: string;
  root?: string;
  port?: number;
  target?: string;
  /** How it is built, chosen in place of the detector's ("Change" on Detected). */
  builder?: string;
}

/** The builders a detection may be built by (its `builders`), in words. */
export const BUILDERS: Record<string, string> = {
  dockerfile: "From its Dockerfile",
  detect: "Detected from its language",
  static: "As a static site",
};

/** The detection, as the settings screen reads it. */
export interface Detected {
  flow: string;
  found: boolean;
  /** What the command line and a person name it by: `host:owner/name`, or the image. */
  repository: string;
  repo: string;
  image: string;
  kind: string;
  framework: string;
  builder: string;
  /**
   * The builders it may be built by instead ("Change" on Detected): none for an image, a stack or
   * an unknown layout, and a Dockerfile only when the directory has one.
   */
  builders: string[];
  /** The builder the detector's own rules decided (another one is `builder` when one was asked). */
  detectedBuilder: string;
  defaultBranch: string;
  ref: string;
  /** `branch`, `tag` or `commit`: a tag or a commit never moves, so no push deploys it. */
  refKind: string;
  branches: string[];
  /** Read through a connection of the workspace (push to deploy needs one). */
  connection: string;
  monorepo: boolean;
  /** The directory deployed (`""` is the repository's own), or `null` when none is picked yet. */
  root: string | null;
  roots: { path: string; framework: string; runnable: boolean }[];
  port: number | null;
  install: string;
  build: string;
  start: string;
  variables: Variable[];
  database: string;
  /** What asked for the database: the dependency and variable names. */
  databaseBecause: string[];
  /** What the target the flow was detected for lacks for this deploy (nothing when none was). */
  compatibility: { target: string; lacks: string[] };
  /**
   * The files that decided the detection, each with the part it decided (`kind`, `root`, `build`,
   * `port`, `database`, `variables`; `""` for a file the reading skipped, and for a flow recorded
   * before the detection said it).
   */
  evidence: { file: string; decided: string; part: string }[];
  findings: Finding[];
  /** The detect fields it was detected with (empty for the first detection, which asks none). */
  asked: Asked;
}

export const findingsOf = (v: unknown): Finding[] =>
  list(v).map((raw) => {
    const f = record(raw);
    return {
      code: text(f.code),
      level: text(f.level),
      subject: text(f.subject),
      fix: text(f.fix),
      next: text(f.next),
    };
  });

/**
 * A detection answer (`POST /v1/deploy-flow/detect`) as the screen reads it, with the detect fields
 * it was asked with (`asked`).
 */
export function detectedOf(answer: unknown, asked: Asked = {}): Detected {
  const a = record(answer);
  const d = record(a.detection);
  const source = record(d.source);
  const plan = record(d.plan);
  const host = text(source.host);
  const repo = text(source.repo);
  const database = list(d.wants)
    .map(record)
    .find((w) => w.kind === "database");
  const compatibility = record(d.compatibility);
  return {
    flow: text(a.flow),
    found: d.found === true,
    repository: host && repo ? `${host}:${repo}` : text(source.image) || text(source.address),
    repo,
    image: text(source.image),
    kind: text(d.kind),
    framework: text(d.framework),
    builder: text(d.builder),
    builders: list(d.builders).map(text).filter(Boolean),
    detectedBuilder: text(d.detected_builder) || text(d.builder),
    defaultBranch: text(source.default_branch) || text(d.default_branch),
    ref: text(source.ref),
    refKind: text(source.ref_kind),
    branches: list(d.branches).map(text).filter(Boolean),
    connection: text(source.connection),
    monorepo: d.monorepo === true,
    // No root picked (a monorepo's several) is not the repository's own.
    root: typeof d.root === "string" ? d.root : null,
    roots: list(d.roots).map((raw) => {
      const r = record(raw);
      return { path: text(r.path), framework: text(r.framework), runnable: r.runnable === true };
    }),
    port: typeof d.port === "number" ? d.port : null,
    install: text(plan.install),
    build: text(plan.build),
    start: text(plan.start),
    variables: list(d.variables).flatMap((raw) => {
      const v = record(raw);
      // A variable's name is a string: a number is no name, so nothing is typed or sent under it.
      const name = typeof v.name === "string" ? v.name : "";
      return name
        ? [
            {
              name,
              required: v.required === true,
              hasDefault: v.has_default === true,
              secretLike: v.secret_like === true,
              providedBy: text(v.provided_by),
            },
          ]
        : [];
    }),
    database: database ? text(database.engine) : "",
    databaseBecause: database ? list(database.because).map(text).filter(Boolean) : [],
    compatibility: {
      target: text(compatibility.target),
      lacks: list(compatibility.items)
        .map(record)
        .filter((i) => i.ok === false)
        .map((i) => text(i.why) || text(i.item))
        .filter(Boolean),
    },
    evidence: list(d.evidence).map((raw) => {
      const e = record(raw);
      return { file: text(e.file), decided: text(e.decided), part: text(e.part) };
    }),
    findings: findingsOf(d.findings),
    asked,
  };
}

/**
 * A flow as `GET /v1/deploy-flow/flows/{flow}` answers it, read as its detection: a plan that
 * changed a detect field detected again and recorded the new detection on the flow, with the detect
 * input it was asked with (`input.detect`).
 */
export function detectedOfFlow(view: unknown): Detected {
  const v = record(view);
  const detect = record(record(v.input).detect);
  const asked: Asked = {};
  for (const field of ["ref", "root", "target", "builder"] as const) {
    if (typeof detect[field] === "string") asked[field] = detect[field] as string;
  }
  if (typeof detect.port === "number") asked.port = detect.port;
  return detectedOf({ flow: v.id, detection: v.detection }, asked);
}

/** The detection's blockers: what the settings' summary lists before any plan is read. */
export const blockersOf = (d: Detected): Finding[] =>
  d.findings.filter((f) => f.level === "blocker");

/** Whether a push can deploy the ref chosen: a tag or a commit never moves (`pinned_ref`). */
export function pinnedRef(d: Detected, s: Settings): boolean {
  const same = s.ref === undefined || s.ref === d.ref;
  return same && (d.refKind === "tag" || d.refKind === "commit");
}

/** What the person chose on the settings screen; `undefined` keeps the detection's default. */
export interface Settings {
  ref?: string;
  root?: string;
  port?: number;
  target?: string;
  project?: string;
  environment?: string;
  name?: string;
  /** `create`, `none`, or an existing database (`res_…`). */
  database?: string;
  /** `generated`, or a host name. */
  domain?: string;
  push?: boolean;
  start?: string;
  install?: string;
  build?: string;
  /** How it is built ("Change" on Detected): one of the detection's `builders`. */
  builder?: string;
  /**
   * Where each variable's value comes from, by name: a map, so a variable named `constructor` or
   * `__proto__` is a name like any other.
   */
  sources: ReadonlyMap<string, Source>;
}

/** Settings that keep every default of the detection. */
export const noSettings = (): Settings => ({ sources: new Map() });

/** Whether a database will be attached under these settings. */
export function withDatabase(d: Detected, s: Settings): boolean {
  const choice = s.database ?? "create";
  return choice === "none" ? false : choice !== "create" || d.database !== "";
}

/** The source the platform gives a variable the person did not choose for (plan §6). */
export function defaultSource(v: Variable, database: boolean): Source {
  if (v.providedBy === "database" && database) return "reference";
  if (v.hasDefault) return v.secretLike ? "generated" : "default";
  return "unset";
}

/**
 * A variable's source under these settings: the person's choice, else the platform's; a required
 * variable nothing provides is typed here (the screen asks for its value). A choice of the
 * database's address with no database falls back to the platform's.
 */
export function sourceOf(v: Variable, d: Detected, s: Settings): Source {
  const database = withDatabase(d, s);
  const chosen = s.sources.get(v.name);
  if (chosen && (chosen !== "reference" || database)) return chosen;
  const platform = defaultSource(v, database);
  return platform === "unset" && v.required ? "given" : platform;
}

/**
 * The required variables that would start without a value: no source, or "typed here" with
 * nothing typed. They block the review ("N required variables are empty").
 */
export function emptyRequired(
  d: Detected,
  s: Settings,
  typed: (name: string) => boolean,
): string[] {
  return d.variables
    .filter((v) => v.required)
    .filter((v) => {
      const source = sourceOf(v, d, s);
      return source === "unset" || (source === "given" && !typed(v.name));
    })
    .map((v) => v.name);
}

/**
 * What else keeps the settings from a plan: a choice the screen shows that the plan would not get.
 * An optional variable set to "Type a value" with nothing typed, "My own domain" without its host
 * name, and "Use an existing one" without the database's id: each said, so the person types it or
 * picks another choice.
 */
export function unfinished(d: Detected, s: Settings, typed: (name: string) => boolean): string[] {
  const out = d.variables
    .filter((v) => !v.required && sourceOf(v, d, s) === "given" && !typed(v.name))
    .map(
      (v) =>
        `${v.name} is set to "Type a value" and nothing is typed: type it, or pick another source.`,
    );
  if (s.domain !== undefined && s.domain !== "generated" && s.domain.trim() === "") {
    out.push("Type your domain's host name, or pick a generated address.");
  }
  if (s.database === "res_") {
    out.push("Type the existing database's id, or pick another database choice.");
  }
  return out;
}

/**
 * The plan's input (`POST /v1/deploy-flow/plans`): the flow, the detect fields that changed (the
 * plan detects again with them) and the choices the person made. Only what differs from the
 * detection's defaults is sent, as the command line sends only its flags, so the copied command
 * asks for the same plan. Never a value.
 */
export function planInput(
  d: Detected,
  s: Settings,
  fixedProject?: string,
): Record<string, unknown> {
  const body: Record<string, unknown> = { flow: d.flow, surface: "console" };
  if (s.ref !== undefined && s.ref !== d.ref) body.ref = s.ref;
  if (s.root !== undefined && s.root !== d.root) body.root = s.root;
  if (s.port !== undefined && s.port !== d.port) body.port = s.port;
  // The target, like the other detect fields, only when it differs from what the flow was detected
  // with: sent again, it would detect again.
  if (s.target && s.target !== d.asked.target) body.target = s.target;
  // A builder the detection offers, when it is not the one the flow was asked with, or else
  // detected with ("Change" on Detected): one chosen before a directory that offers no such builder
  // is not sent. The detected one goes back in place of one asked that this directory refuses.
  if (
    s.builder &&
    s.builder !== (d.asked.builder ?? d.detectedBuilder) &&
    d.builders.includes(s.builder)
  ) {
    body.builder = s.builder;
  }
  const project = fixedProject ?? s.project;
  if (project) body.project = project;
  if (s.environment) body.environment = s.environment;
  if (s.name) body.name = s.name;
  // `res_` alone is "an existing one" chosen before its id is typed: nothing to send yet.
  if (s.database !== undefined && s.database !== "create" && s.database !== "res_") {
    body.database = s.database;
  }
  if (s.domain && s.domain !== "generated") body.domain = s.domain;
  if (s.push === false) body.push = false;
  const build: Record<string, string> = {};
  for (const step of ["install", "build", "start"] as const) {
    const value = s[step];
    if (value !== undefined && value !== d[step]) build[step] = value;
  }
  if (Object.keys(build).length > 0) body.build = build;
  const database = withDatabase(d, s);
  const variables: [string, Source][] = [];
  for (const v of d.variables) {
    const source = sourceOf(v, d, s);
    if (source === "unset") continue;
    if (source === "given" || source !== defaultSource(v, database))
      variables.push([v.name, source]);
  }
  // `fromEntries` makes each name an own property: `__proto__` is sent as a variable, never taken
  // for the object's prototype.
  if (variables.length > 0) body.variables = Object.fromEntries(variables);
  return body;
}

/** A value with every object's keys in one order, so two of them compare as text. */
const canonical = (value: unknown): unknown => {
  if (Array.isArray(value)) return value.map(canonical);
  if (value === null || typeof value !== "object") return value;
  const entries = Object.entries(value).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
  return Object.fromEntries(entries.map(([k, v]) => [k, canonical(v)]));
};

/**
 * Whether two plan inputs ask the same choices, the detect fields aside (they detect again, and the
 * flow read again holds them). After a plan that detected again, the review plans once more when
 * the new detection's input differs, so the plan shown is the one Deploy sends.
 */
export function sameChoices(a: Record<string, unknown>, b: Record<string, unknown>): boolean {
  const rest = (o: Record<string, unknown>) =>
    JSON.stringify(
      canonical(
        Object.fromEntries(
          Object.entries(o).filter(([k]) => !(DETECT_FIELDS as readonly string[]).includes(k)),
        ),
      ),
    );
  return rest(a) === rest(b);
}

/** One operation of a plan. */
export interface PlanOp {
  seq: number;
  op: string;
  subject: string;
  reuse: boolean;
  input: Record<string, unknown>;
}

/** A plan (`POST /v1/deploy-flow/plans`) as the review reads it. */
export interface Plan {
  flow: string;
  operations: PlanOp[];
  skipped: { op: string; subject: string; reason: string }[];
  notDone: string[];
  findings: Finding[];
  blocked: boolean;
  hash: string;
}

export function planOf(answer: unknown): Plan {
  const p = record(answer);
  const findings = findingsOf(p.findings);
  return {
    flow: text(p.flow),
    operations: list(p.operations).map((raw) => {
      const o = record(raw);
      return {
        seq: typeof o.seq === "number" ? o.seq : 0,
        op: text(o.op),
        subject: text(o.subject),
        reuse: o.reuse === true,
        input: record(o.input),
      };
    }),
    skipped: list(p.skipped).map((raw) => {
      const s = record(raw);
      return { op: text(s.op), subject: text(s.subject), reason: text(s.reason) };
    }),
    notDone: list(p.not_done).map(text).filter(Boolean),
    findings,
    blocked: p.blocked === true || findings.some((f) => f.level === "blocker"),
    hash: text(p.plan_hash),
  };
}

/** Why a plan deploys nothing (its `deploy` skipped), or `null` when it deploys. */
export function deploysNothing(plan: Plan): string | null {
  if (plan.operations.some((o) => o.op === "deploy")) return null;
  const skipped = plan.skipped.find((s) => s.op === "deploy");
  return reasonWords(skipped?.reason || "not_deployed");
}

const KINDS: Record<string, string> = {
  ensure_connection: "connection",
  create_project: "project",
  create_environment: "environment",
  create_database: "database",
  create_resource: "app",
  set_variable: "variable",
  register_trigger: "push to deploy",
  deploy: "deployment",
};

/** How the plan writes a value typed here: a text, not a template. */
// biome-ignore lint/suspicious/noTemplateCurlyInString: the plan writes a typed value as ${given}, and this is its text
const GIVEN = "${given}";

/** The plan's operations as `PlanPreview` rows. */
export function planRows(plan: Plan): PlanRow[] {
  return plan.operations.map((o) => {
    const kind = (Object.hasOwn(KINDS, o.op) ? KINDS[o.op] : undefined) ?? o.op;
    if (o.reuse) return { action: "unchanged", target: o.subject, kind };
    if (o.op === "set_variable") {
      const from = o.input.generator
        ? "generated once"
        : text(o.input.value) === GIVEN
          ? "the value you typed"
          : text(o.input.value).startsWith("${{")
            ? `from ${text(o.input.value).replace(/^\$\{\{\s*|\s*\}\}$/g, "")}`
            : "set";
      return { action: "update", target: o.subject, kind, changes: [`value: ${from}`] };
    }
    if (o.op === "register_trigger") {
      return { action: "update", target: o.subject, kind, changes: ["deploys every push"] };
    }
    return { action: "create", target: o.subject, kind };
  });
}

/** What the plan leaves undone, in words. */
export function skippedWords(s: { op: string; subject: string; reason: string }): string {
  if (s.op === "set_variable" && s.reason === "app_default") {
    return `${s.subject}: left to the app's own default`;
  }
  return `${opWords(s.op, s.subject)}: ${reasonWords(s.reason)}`;
}

/** Where on the settings screen a finding's fix is made (its `next`), or a page elsewhere. */
export function fixPlace(f: Finding): { section: string } | { href: string } | null {
  switch (f.next) {
    case "set_variable":
      return { section: "variables" };
    case "pick_port":
      return { section: "port" };
    case "pick_root":
      return { section: "root" };
    case "pick_target":
      return { section: "target" };
    case "change_name":
      return { section: "names" };
    case "set_build":
      return { section: "build" };
    case "verify_domain":
      return { section: "domain" };
    case "connect_git":
      return { href: GIT_SETTINGS };
    // A stack's port variables (`port_values`) have no input on this screen yet: the finding is
    // said as a plain message, its fix naming what to give.
    case "set_port_values":
      return null;
    default:
      return f.code === "name.taken" ? { section: "names" } : null;
  }
}

/** A shell word: as it is when it is safe, else in single quotes. */
export function shellWord(word: string): string {
  return /^[A-Za-z0-9_@%+=:,./-]+$/.test(word) ? word : `'${word.replace(/'/g, `'"'"'`)}'`;
}

/**
 * The same request as a command line (plan §9), and what the command line cannot say. It never
 * holds a value: a typed value is `--var NAME=-`, read from standard input.
 */
export function cliCommand(
  d: Detected,
  s: Settings,
  fixedProject?: string,
): { command: string; notes: string[] } {
  const input = planInput(d, s, fixedProject);
  const words = ["ever-one", "deploy", shellWord(d.repository)];
  const flag = (name: string, value: unknown) => {
    if (value !== undefined && value !== "") words.push(name, shellWord(String(value)));
  };
  // A command line detects from the start: a detect field the flow was detected with (a root picked
  // and planned) is given again even when this plan does not change it.
  const detect = (field: (typeof DETECT_FIELDS)[number]) => input[field] ?? d.asked[field];
  flag("--ref", detect("ref"));
  // The repository's own directory is `.` on a command line.
  flag("--root", detect("root") === "" ? "." : detect("root"));
  flag("--port", detect("port"));
  flag("--target", detect("target"));
  // Another directory or ref drops the builder asked for the old one, as the plan does.
  const moved = input.root !== undefined || input.ref !== undefined;
  flag("--builder", input.builder ?? (moved ? undefined : d.asked.builder));
  flag("--project", input.project);
  flag("--env", input.environment);
  flag("--name", input.name);
  flag("--database", input.database);
  flag("--domain", input.domain);
  if (input.push === false) words.push("--no-push");
  const notes: string[] = [];
  const variables = record(input.variables);
  const given = Object.keys(variables).filter((n) => variables[n] === "given");
  // The command line reads one value from standard input, so it is given one: the rest are said.
  for (const name of given.slice(0, 1)) words.push("--var", `${shellWord(name)}=-`);
  for (const [name, source] of Object.entries(variables)) {
    if (source === "generated") words.push("--generate", shellWord(name));
    else if (source !== "given") {
      notes.push(
        source === "default"
          ? `It cannot keep the app's own default for ${name}: it generates a value.`
          : `It cannot take ${name} from the database: give it with --var.`,
      );
    }
  }
  if (given.length > 1) {
    notes.push(
      `It reads one value from standard input (${given[0]}'s, piped): set ${given
        .slice(1)
        .join(", ")} on the app afterwards.`,
    );
  }
  if (input.build) notes.push("It does not change build or start commands.");
  return { command: words.join(" "), notes };
}
