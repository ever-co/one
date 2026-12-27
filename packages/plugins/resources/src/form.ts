// Pure helpers of the resource page and the create dialog (spec 046), tested with `node --test`.
// No imports: Node runs `form.test.mjs` against this file as it is.

/** A resource's page (spec 046 decision 2): the path names it, the tab is a segment. */
export function resourceHref(
  project: string,
  environment: string,
  name: string,
  tab?: string,
): string {
  const e = encodeURIComponent;
  const base = `/projects/${e(project)}/env/${e(environment)}/r/${e(name)}`;
  return tab && tab !== "overview" ? `${base}/${e(tab)}` : base;
}

/** A resource name the API accepts: `[a-z][a-z0-9-]{0,40}`. */
export function validName(name: string): boolean {
  return /^[a-z][a-z0-9-]{0,40}$/.test(name);
}

/** An image reference the kinds' schemas accept: a registry or owner path, an optional tag or digest. */
export function validImage(image: string): boolean {
  return (
    image.length >= 3 &&
    image.length <= 300 &&
    /^[a-z0-9][a-z0-9.:-]*(\/[a-z0-9._-]+)+(:[A-Za-z0-9._-]{1,128}|@sha256:[0-9a-f]{64})?$/.test(
      image,
    )
  );
}

/**
 * `.env`-style lines (`KEY=value`, blank lines and `#` comments skipped) as pairs, or the first
 * line that is not one. Values are taken as written: no quotes are removed.
 */
export function parseEnvLines(
  text: string,
): { env: Record<string, string>; problem?: undefined } | { problem: string } {
  const env: Record<string, string> = {};
  for (const [index, raw] of text.split("\n").entries()) {
    const line = raw.trim();
    if (!line || line.startsWith("#")) continue;
    const at = line.indexOf("=");
    const key = at < 0 ? line : line.slice(0, at).trim();
    if (at < 0 || !/^[A-Za-z_][A-Za-z0-9_]{0,127}$/.test(key)) {
      return { problem: `Line ${index + 1} is not NAME=value (a name is letters, digits and _).` };
    }
    env[key] = line.slice(at + 1).trim();
  }
  return { env };
}

/** What the create dialog collects; every field is the text the person typed. */
export interface CreateForm {
  name: string;
  /** app, job */
  image?: string;
  /** app: the port the first process listens on. */
  port?: string;
  /** app */
  replicas?: string;
  /** app, job: `.env`-style lines. Plain values only: a secret is referenced, never typed here. */
  env?: string;
  /** job: one argument per line. */
  command?: string;
  /** job: five cron fields. */
  schedule?: string;
  /** database */
  engine?: string;
  /** database */
  version?: string;
  /** database, volume */
  size_mib?: string;
  /** any other kind: the spec as JSON. */
  json?: string;
}

export type Built =
  | { spec: Record<string, unknown>; problem?: undefined }
  | { problem: string; spec?: undefined };

function whole(text: string | undefined, min: number, max: number): number | null | "bad" {
  const t = (text ?? "").trim();
  if (!t) return null;
  if (!/^[0-9]+$/.test(t)) return "bad";
  const n = Number(t);
  return n >= min && n <= max ? n : "bad";
}

const IMAGE_HINT = "An image is a registry path with an optional tag or digest, such as";

/**
 * The spec a kind's create form describes, or the first problem with it, in the person's terms.
 * The server's schema stays the authority; this only keeps an obviously wrong form off the wire.
 */
export function buildSpec(kind: string, form: CreateForm): Built {
  const image = (form.image ?? "").trim();
  const withEnv = (spec: Record<string, unknown>): Built => {
    const parsed = parseEnvLines(form.env ?? "");
    if (parsed.problem !== undefined) return { problem: parsed.problem };
    if (Object.keys(parsed.env).length > 0) spec.env = parsed.env;
    return { spec };
  };
  switch (kind) {
    case "app": {
      if (!validImage(image)) return { problem: `${IMAGE_HINT} ghcr.io/acme/web:1.4.` };
      const port = whole(form.port, 1, 65535);
      if (port === "bad") return { problem: "A port is a number from 1 to 65535." };
      const replicas = whole(form.replicas, 0, 1000);
      if (replicas === "bad") return { problem: "Replicas is a number from 0 to 1000." };
      const spec: Record<string, unknown> = { image };
      if (port !== null || replicas !== null) {
        const process: Record<string, unknown> = { name: form.name };
        if (port !== null) process.ports = [{ name: "http", port, expose: "public" }];
        if (replicas !== null) process.replicas = replicas;
        spec.processes = [process];
      }
      return withEnv(spec);
    }
    case "job": {
      if (!validImage(image)) return { problem: `${IMAGE_HINT} ghcr.io/acme/tasks:1.4.` };
      const command = (form.command ?? "")
        .split("\n")
        .map((part) => part.trim())
        .filter(Boolean);
      if (command.length === 0) return { problem: "A job needs a command: one argument per line." };
      const spec: Record<string, unknown> = { image, command };
      const schedule = (form.schedule ?? "").trim();
      if (schedule) {
        if (!/^[0-9*/,-]+( [0-9*/,-]+){4}$/.test(schedule)) {
          return { problem: "A schedule is five cron fields, such as 0 3 * * *." };
        }
        spec.schedule = schedule;
      }
      return withEnv(spec);
    }
    case "database": {
      const engine = (form.engine ?? "").trim();
      if (!/^[a-z][a-z0-9-]{0,30}$/.test(engine)) {
        return { problem: "An engine is a lower-case name, such as postgres." };
      }
      const spec: Record<string, unknown> = { engine };
      const version = (form.version ?? "").trim();
      if (version) {
        if (!/^[0-9A-Za-z.-]{1,32}$/.test(version)) {
          return { problem: "A version looks like 17 or 8.4." };
        }
        spec.version = version;
      }
      const size = whole(form.size_mib, 1, 16777216);
      if (size === "bad") return { problem: "A size is a whole number of MiB." };
      if (size !== null) spec.size_mib = size;
      return { spec };
    }
    case "volume": {
      const size = whole(form.size_mib, 1, 16777216);
      if (size === "bad") return { problem: "A size is a whole number of MiB." };
      return { spec: size === null ? {} : { size_mib: size } };
    }
    default: {
      const text = (form.json ?? "").trim();
      if (!text) return { spec: {} };
      try {
        const spec: unknown = JSON.parse(text);
        if (typeof spec !== "object" || spec === null || Array.isArray(spec)) {
          return { problem: "A spec is a JSON object." };
        }
        return { spec: spec as Record<string, unknown> };
      } catch {
        return { problem: "The spec is not valid JSON." };
      }
    }
  }
}

/** The command that creates the same resource from a terminal. */
export function createCommand(
  project: string,
  environment: string,
  kind: string,
  name: string,
  spec: Record<string, unknown>,
): string {
  const json = JSON.stringify(spec);
  const tail = json === "{}" ? "" : ` --spec '${json.replaceAll("'", "'\\''")}'`;
  // Only a name the API would take is printed: anything else typed so far stays out of a command.
  const shown = validName(name) ? name : "<name>";
  return `ever-one resources create --project ${project} --env ${environment} --kind ${kind} ${shown}${tail}`;
}

/** The labels a person may edit, as `key=value` lines (the platform's `ever.*` are not theirs). */
export function editableLabels(labels: Record<string, string>): string {
  return Object.entries(labels)
    .filter(([key]) => !key.startsWith("ever."))
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([key, value]) => (value ? `${key}=${value}` : key))
    .join("\n");
}

/** `key=value` lines as labels, or `null` when a key is not a label key or is the platform's. */
export function parseLabelLines(text: string): Record<string, string> | null {
  const out: Record<string, string> = {};
  for (const raw of text.split("\n")) {
    const line = raw.trim();
    if (!line) continue;
    const at = line.indexOf("=");
    const key = (at < 0 ? line : line.slice(0, at)).trim();
    const value = at < 0 ? "" : line.slice(at + 1).trim();
    if (!/^[a-z][a-z0-9_.-]{0,62}$/.test(key) || key.startsWith("ever.") || value.length > 63) {
      return null;
    }
    out[key] = value;
  }
  return Object.keys(out).length > 32 ? null : out;
}

/** What a phase means for the person looking at the resource, in a sentence. */
export function phaseHelp(phase: string): string {
  switch (phase) {
    case "pending-target":
      return "It is defined and has nowhere to run yet. It starts once it is placed on a target: attach a server or a cluster, then set where it runs under Settings.";
    case "pending":
      return "It is accepted and waits for its target to pick it up.";
    case "deploying":
      return "Its target is rolling out the newest change.";
    case "running":
      return "Everything it declares is running.";
    case "degraded":
      return "It runs, but not everything it declares is healthy.";
    case "failed":
      return "Its target could not run it. The conditions say why.";
    case "stopped":
      return "It is stopped on purpose and keeps its definition.";
    case "asleep":
      return "It scaled to zero while idle and wakes on its next request.";
    case "paused":
      return "Someone paused it: no deploy, upgrade or rotation touches it until it is resumed.";
    case "deleting":
      return "It is being removed from its target.";
    default:
      return "";
  }
}
