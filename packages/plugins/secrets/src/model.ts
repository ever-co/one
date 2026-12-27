/**
 * The variables pages' logic with no DOM and no network (spec 030 / H09): how a place is addressed,
 * how a variable reads in a table, the `.env` text of the bulk editor, and what to offer while a
 * `${{ }}` reference is being typed.
 */

export type Kind = "plain" | "secret" | "reference" | "generated" | "file" | "external";

/** A variable as the API lists it: a secret's value is never part of it. */
export interface Variable {
  id: string;
  scope: "workspace" | "project" | "environment" | "resource";
  name: string;
  kind: Kind;
  secret: boolean;
  value?: string;
  looks_secret?: string;
  environment_name?: string;
  phase: "runtime" | "build" | "both";
  inherit: boolean;
  multiline: boolean;
  literal: boolean;
  required: boolean;
  description?: string;
  file?: { mount_path?: string };
  external?: { binding: string; path: string; key: string };
  generator?: { type?: string; of?: string };
  value_version?: string;
  backend?: string;
  updated_at: string;
}

/** Where variables live: exactly one of the four, as the API names them. */
export interface Place {
  workspace?: boolean;
  project?: string;
  environment?: string;
  resource?: string;
  /** Narrows a workspace or project variable to one environment name. */
  environment_name?: string;
}

/** The query string that names a place (`workspace=true`, `project=shop`, …). */
export function placeQuery(place: Place): string {
  const q = new URLSearchParams();
  if (place.workspace) q.set("workspace", "true");
  for (const key of ["project", "environment", "resource", "environment_name"] as const) {
    const value = place[key];
    if (value) q.set(key, value);
  }
  return q.toString();
}

/** A kind's tone in the console's status vocabulary (`StatusChip`). */
type KindTone = "neutral" | "info" | "warning";

const KINDS: Record<Kind, { label: string; tone: KindTone }> = {
  plain: { label: "Plain", tone: "neutral" },
  secret: { label: "Secret", tone: "warning" },
  reference: { label: "Reference", tone: "info" },
  generated: { label: "Generated", tone: "info" },
  file: { label: "File", tone: "neutral" },
  external: { label: "Secret manager", tone: "info" },
};

export function kindView(kind: string): { label: string; tone: KindTone } {
  return Object.hasOwn(KINDS, kind) ? KINDS[kind as Kind] : { label: kind, tone: "neutral" };
}

/** What a table shows for a variable's value: never more than one line, never a secret. */
export function shownValue(v: Variable): string {
  if (v.kind === "file") return `→ ${v.file?.mount_path ?? "?"}`;
  if (v.kind === "external" && v.external) {
    return `${v.external.binding}/${v.external.path}#${v.external.key}`;
  }
  if (v.secret) return "<set>";
  const [first = "", ...rest] = (v.value ?? "").split("\n");
  return rest.length > 0 ? `${first} …` : first;
}

const RESERVED = ["ONE_", "EVER_ONE_", "EVER_AUTH_"];

/** Why a name cannot be a variable's, or `null` when it can. */
export function nameProblem(name: string): string | null {
  if (name === "") return null;
  if (!/^[A-Za-z_][A-Za-z0-9_]{0,127}$/.test(name)) {
    return "Use letters, digits and _, and don't start with a digit.";
  }
  const reserved = RESERVED.find((prefix) => name.toUpperCase().startsWith(prefix));
  return reserved ? `Names under ${reserved} are the platform's own.` : null;
}

// ── the `.env` editor ───────────────────────────────────────────────────────

/** What stands for a secret's value in the editor; a line left at it is not sent. */
export const SET = "<set>";

function quoted(value: string): string {
  if (value !== "" && /^[\w.\-/:@,+=]*$/.test(value)) return value;
  const escaped = value
    .replace(/\\/g, "\\\\")
    .replace(/"/g, '\\"')
    .replace(/\n/g, "\\n")
    .replace(/\r/g, "\\r")
    .replace(/\t/g, "\\t")
    .replace(/\$/g, "\\$");
  return `"${escaped}"`;
}

/**
 * A place's variables as `.env` text: plain values and references as they are, a secret as
 * `NAME=<set>`, and what an import does not replace (generated values, files, keys of a secret
 * manager) as a comment.
 */
export function editorText(variables: Variable[]): string {
  const lines = variables.map((v) => {
    if (v.kind === "generated" || v.kind === "file" || v.kind === "external") {
      return `# ${v.name} is ${kindView(v.kind).label.toLowerCase()}: edit it in the table`;
    }
    if (v.secret) return `${v.name}=${SET}`;
    const value = v.value ?? "";
    // A reference reads best bare; one a bare value would not carry back (spaces at either end, a
    // ` #`, a quote, a backslash, a line break) is quoted, its `$` escaped, which reads back the same.
    const bare = v.kind === "reference" && !/^\s|\s$|\s#|["'\\\n\r]/.test(value);
    return `${v.name}=${bare ? value : quoted(value)}`;
  });
  return lines.length > 0 ? `${lines.join("\n")}\n` : "";
}

/** The names whose line still reads `NAME=<set>`: their secrets stay as they are. */
export function editorSkips(text: string): string[] {
  const names: string[] = [];
  for (const raw of text.split("\n")) {
    const line = raw.trim().replace(/^export\s+/, "");
    const at = line.indexOf("=");
    if (at <= 0 || line.startsWith("#")) continue;
    if (line.slice(at + 1).trim() === SET) names.push(line.slice(0, at).trim());
  }
  return names;
}

// ── references ──────────────────────────────────────────────────────────────

/** What a reference can be completed from. */
export interface SuggestContext {
  /** Variable names by where they live. */
  self?: string[];
  environment?: string[];
  project?: string[];
  workspace?: string[];
  /** The other resources of the environment, by name. */
  resources?: string[];
  /** The labels of the bound secret managers. */
  bindings?: string[];
}

export interface Suggestion {
  /** What the list shows. */
  label: string;
  /** What it is. */
  detail: string;
  /** The text to put in place of what was typed since `${{`. */
  insert: string;
  /** Whether the reference is complete (the editor then closes it with ` }}`). */
  done: boolean;
}

const OUTPUTS = ["internal_url", "internal_host", "port", "url", "host"];
const SCOPES = ["self", "environment", "project", "workspace"] as const;
const SCOPE_DETAIL: Record<(typeof SCOPES)[number], string> = {
  self: "a variable of this resource",
  environment: "a variable of the environment",
  project: "a shared variable of the project",
  workspace: "a shared variable of the workspace",
};

/**
 * The reference being typed at `cursor`: where its text starts and what was typed, or `null`
 * when the cursor is not inside an open `${{`.
 */
export function openReference(
  text: string,
  cursor: number,
): { from: number; typed: string } | null {
  const before = text.slice(0, cursor);
  const open = before.lastIndexOf("${{");
  if (open < 0 || before.indexOf("}}", open) >= 0) return null;
  const inner = before.slice(open + 3);
  if (inner.includes("\n")) return null;
  const typed = inner.trimStart();
  return { from: cursor - typed.length, typed };
}

/** What to offer for the reference being typed at `cursor` (at most 8, best first). */
export function suggest(text: string, cursor: number, context: SuggestContext): Suggestion[] {
  const open = openReference(text, cursor);
  if (!open) return [];
  const typed = open.typed;
  const out: Suggestion[] = [];
  const dot = typed.indexOf(".");
  if (typed.startsWith("ext:")) {
    const label = typed.slice(4);
    if (!label.includes("/")) {
      for (const binding of context.bindings ?? []) {
        if (binding.startsWith(label)) {
          out.push({
            label: `ext:${binding}/`,
            detail: "a key of this secret manager: add its path and #key",
            insert: `ext:${binding}/`,
            done: false,
          });
        }
      }
    }
  } else if (dot >= 0) {
    const head = typed.slice(0, dot);
    const tail = typed.slice(dot + 1);
    const scope = SCOPES.find((s) => s === head);
    const names = scope
      ? (context[scope] ?? [])
      : (context.resources ?? []).includes(head)
        ? OUTPUTS
        : [];
    for (const name of names) {
      if (name.startsWith(tail)) {
        out.push({
          label: `${head}.${name}`,
          detail: scope ? SCOPE_DETAIL[scope] : `an output of ${head}`,
          insert: `${head}.${name}`,
          done: true,
        });
      }
    }
  } else {
    for (const scope of SCOPES) {
      if (scope.startsWith(typed) && (context[scope] ?? []).length > 0) {
        out.push({
          label: `${scope}.`,
          detail: SCOPE_DETAIL[scope],
          insert: `${scope}.`,
          done: false,
        });
      }
    }
    for (const resource of context.resources ?? []) {
      if (resource.startsWith(typed)) {
        out.push({
          label: `${resource}.`,
          detail: "an output of this resource",
          insert: `${resource}.`,
          done: false,
        });
      }
    }
    if ("ext:".startsWith(typed) && (context.bindings ?? []).length > 0) {
      out.push({
        label: "ext:",
        detail: "a key of a bound secret manager",
        insert: "ext:",
        done: false,
      });
    }
  }
  return out.slice(0, 8);
}

/** `text` with `suggestion` accepted at `cursor`, and where the cursor then stands. */
export function accept(
  text: string,
  cursor: number,
  suggestion: Suggestion,
): { text: string; cursor: number } {
  const open = openReference(text, cursor);
  if (!open) return { text, cursor };
  const closing = suggestion.done ? " }}" : "";
  // A reference already closed further on the line keeps its own closing.
  const rest = text.slice(cursor);
  const closed = suggestion.done && /^\s*\}\}/.test(rest);
  const insert = suggestion.insert + (closed ? "" : closing);
  return {
    text: text.slice(0, open.from) + insert + rest,
    cursor: open.from + insert.length,
  };
}

// ── imports and changes ─────────────────────────────────────────────────────

export interface ImportEntry {
  name: string;
  line: number;
  action: "create" | "update" | "unchanged" | "conflict" | "skip" | "failed";
  kind?: string;
  reason?: string;
}

export interface ImportReport {
  applied: boolean;
  summary: Record<string, number>;
  entries: ImportEntry[];
  errors?: { line: number; message: string }[];
  warnings?: string[];
}

const ORDER = ["create", "update", "unchanged", "conflict", "skip", "failed"];
const WORDS: Record<string, [string, string]> = {
  create: ["new", "new"],
  update: ["changed", "changed"],
  unchanged: ["unchanged", "unchanged"],
  conflict: ["conflict", "conflicts"],
  skip: ["left as it is", "left as they are"],
  failed: ["failed", "failed"],
};

/** "3 new, 2 changed, 1 conflict": what an import would do, or did. */
export function importSummary(report: Pick<ImportReport, "summary">): string {
  const parts = ORDER.filter((action) => (report.summary[action] ?? 0) > 0).map((action) => {
    const n = report.summary[action] ?? 0;
    const words = WORDS[action] ?? [action, action];
    return `${n} ${n === 1 ? words[0] : words[1]}`;
  });
  return parts.length > 0 ? parts.join(", ") : "nothing to import";
}

/** Whether an import can be applied: nothing unreadable, nothing left to decide, something to do. */
export function canApply(report: ImportReport): boolean {
  const pending = (report.summary.create ?? 0) + (report.summary.update ?? 0);
  return (report.errors ?? []).length === 0 && (report.summary.conflict ?? 0) === 0 && pending > 0;
}

/** "DATABASE_URL, API_TOKEN and 3 more": the names that differ from the running release. */
export function driftNames(names: string[], show = 3): string {
  const shown = names.slice(0, show);
  const more = names.length - shown.length;
  if (shown.length === 0) return "";
  if (more > 0) return `${shown.join(", ")} and ${more} more`;
  return shown.length > 1
    ? `${shown.slice(0, -1).join(", ")} and ${shown.at(-1)}`
    : (shown[0] ?? "");
}

// ── keys ────────────────────────────────────────────────────────────────────

/**
 * The option an arrow, Home or End key moves to in a list of `count` (the arrows wrap around);
 * `null` for any other key, or an empty list.
 */
export function nextActive(key: string, active: number, count: number): number | null {
  if (count <= 0) return null;
  switch (key) {
    case "ArrowDown":
      return (active + 1) % count;
    case "ArrowUp":
      return (active - 1 + count) % count;
    case "Home":
      return 0;
    case "End":
      return count - 1;
    default:
      return null;
  }
}

// ── secret managers ─────────────────────────────────────────────────────────

export interface ManagerField {
  name: string;
  label: string;
  placeholder?: string;
  optional?: boolean;
}

export interface Manager {
  label: string;
  fields: ManagerField[];
  /** What the credential is, and whether it is several lines (a key file, a pair as JSON). */
  credential: { label: string; hint: string; multiline?: boolean };
  /** What `<path>` and `<key>` of a reference mean there. */
  path: string;
}

const MANAGERS: Record<string, Manager> = {
  openbao: {
    label: "OpenBao or Vault (KV v2)",
    fields: [
      { name: "addr", label: "Address", placeholder: "https://bao.example.com:8200" },
      { name: "mount", label: "Mount", placeholder: "secret", optional: true },
      { name: "namespace", label: "Namespace", optional: true },
    ],
    credential: { label: "Token", hint: "A token that may read the paths you will refer to." },
    path: "the entry's path under the mount; the key is a field of the entry",
  },
  doppler: {
    label: "Doppler",
    fields: [{ name: "project", label: "Project" }],
    credential: { label: "Token", hint: "A token that may read the project." },
    path: "the config (prd, stg, …); the key is the secret's name",
  },
  aws: {
    label: "AWS Secrets Manager or Parameter Store",
    fields: [
      { name: "region", label: "Region", placeholder: "eu-central-1" },
      { name: "service", label: "Service", placeholder: "secretsmanager or ssm", optional: true },
    ],
    credential: {
      label: "Access key (JSON)",
      hint: '{"access_key_id": "…", "secret_access_key": "…"}',
      multiline: true,
    },
    path: "the secret's or parameter's name; the key is a field of its JSON, or value",
  },
  gcp: {
    label: "Google Cloud Secret Manager",
    fields: [{ name: "project", label: "Project id" }],
    credential: {
      label: "Service account key (JSON)",
      hint: "The key file of a service account that may access the secrets.",
      multiline: true,
    },
    path: "the secret's name; the key is a field of its JSON, or value",
  },
  azure: {
    label: "Azure Key Vault",
    fields: [
      { name: "vault", label: "Vault name" },
      { name: "tenant", label: "Directory (tenant) id" },
      { name: "client_id", label: "Application (client) id" },
    ],
    credential: { label: "Client secret", hint: "The application's client secret." },
    path: "the secret's name; the key is a field of its JSON, or value",
  },
  infisical: {
    label: "Infisical",
    fields: [
      { name: "project", label: "Project id" },
      { name: "addr", label: "Address", placeholder: "https://app.infisical.com", optional: true },
    ],
    credential: {
      label: "Access token, or machine identity (JSON)",
      hint: 'A token, or {"client_id": "…", "client_secret": "…"}',
      multiline: true,
    },
    path: "the environment, and a folder when there is one (prod/billing); the key is the secret's name",
  },
};

/** What the console knows about a manager; an unknown one is bound with its settings as JSON. */
export function managerOf(id: string): Manager | null {
  return Object.hasOwn(MANAGERS, id) ? (MANAGERS[id] ?? null) : null;
}

/** The settings a form's fields make: empty optional fields are left out. */
export function managerConfig(id: string, values: Record<string, string>): Record<string, string> {
  const config: Record<string, string> = {};
  for (const field of managerOf(id)?.fields ?? []) {
    const value = (values[field.name] ?? "").trim();
    if (value !== "") config[field.name] = value;
  }
  return config;
}

/** The required settings still empty, by label. */
export function managerMissing(id: string, values: Record<string, string>): string[] {
  return (managerOf(id)?.fields ?? [])
    .filter((field) => !field.optional && (values[field.name] ?? "").trim() === "")
    .map((field) => field.label);
}

/** Why a label cannot name a binding, or `null` when it can. */
export function labelProblem(label: string): string | null {
  if (label === "") return null;
  if (!/^[A-Za-z0-9_-]{1,64}$/.test(label)) return "Use letters, digits, - and _.";
  return label.startsWith("sbd_") ? "A label cannot start with sbd_." : null;
}

/** The reference that reads `key` at `path` through the binding `label`. */
export function referenceTo(label: string, path: string, key: string): string {
  return `\${{ ext:${label}/${path}#${key} }}`;
}
