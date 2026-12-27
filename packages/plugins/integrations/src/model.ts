/**
 * The integrations page's pure rules: the census shapes, grouping, what a write's result means,
 * and the form generated from a plugin's `configSchema`. No Solid, no DOM — `node --test` runs
 * `model.test.mjs` against this file as it is (Node strips the type annotations).
 */

// ── the API ─────────────────────────────────────────────────────────────────

export type PluginKind = "provider" | "extension" | "library" | "docs";

/** One framework plugin, as `0 plugin list --json` reports it. Extra fields are kept and shown. */
export interface InstalledPlugin {
  name: string;
  kind: PluginKind | string;
  category?: string | null;
  enabled?: boolean | null;
  degraded?: unknown;
  configSchema?: unknown;
  secretDescriptors?: unknown;
  description?: string | null;
  deployerConfigurable?: boolean | null;
  [field: string]: unknown;
}

export interface LastResult {
  action: string;
  plugin: string | null;
  ok: boolean;
  /** The framework's own answer (the `output` of its `{ok, exitCode, output}` line). */
  result: unknown;
  /** Done, with something to know (a skill that was already there). */
  warning?: string | null;
}

/** `GET /v1/integrations?project=`. */
export interface Snapshot {
  state: "empty" | "refreshing" | "ready" | "failed";
  plugins: InstalledPlugin[];
  last_result?: LastResult | null;
  error?: string | null;
  refreshed_at?: string | null;
  /** When the snapshot last changed (a census, a change's result). */
  updated_at?: string | null;
  /** A change or a census holds the project; a run that never reported stops holding it. */
  busy?: boolean;
}

/** One package of the framework's catalogue (`@ever-zero/catalog`), what `0 add <name>` installs. */
export interface CatalogPlugin {
  package: string;
  name: string;
  aliases: string[];
  group: string;
  addable: boolean;
  description: string;
  secrets: string[];
  installed: boolean;
  /** In ever.yml (as `0 add` reported) but not in the census: a package with no plugin manifest. */
  declared_only?: boolean;
}

/** One catalogued skill, which `0 add <name>` pulls into `.ever/skills/`. */
export interface CatalogSkill {
  name: string;
  family: string;
  rank: string;
  description: string;
  when: string;
}

/** `GET /v1/integrations/catalog?project=`. */
export interface Catalog {
  catalog: string;
  version: string;
  commit: string;
  /** Whether the project has a census to mark installed packages against. */
  listed: boolean;
  plugins: CatalogPlugin[];
  skills: CatalogSkill[];
}

// ── plugins ─────────────────────────────────────────────────────────────────

/** `table[key]`, own entries only: a server string like "constructor" is not a label. */
function lookup<T>(table: Record<string, T>, key: unknown): T | undefined {
  return typeof key === "string" && Object.hasOwn(table, key) ? table[key] : undefined;
}

const KIND_LABEL: Record<string, string> = {
  provider: "Provider",
  extension: "Extension",
  library: "Library",
  docs: "Docs",
};

export function kindLabel(kind: unknown): string {
  const k = typeof kind === "string" ? kind : "";
  return lookup(KIND_LABEL, k) ?? (k ? k.charAt(0).toUpperCase() + k.slice(1) : "Plugin");
}

/** Library and docs plugins are always there; a plugin the framework locks is changed in Git. */
export function toggleable(plugin: InstalledPlugin): boolean {
  return (
    plugin.kind !== "library" && plugin.kind !== "docs" && plugin.deployerConfigurable !== false
  );
}

/** Degraded, and why when the census says: `true`, a reason string, or `{reason|message}`. */
export function degradation(plugin: InstalledPlugin): { reason: string | null } | null {
  const d = plugin.degraded;
  if (d === true) return { reason: null };
  if (typeof d === "string" && d.trim()) return { reason: d.trim() };
  if (typeof d === "object" && d !== null && !Array.isArray(d)) {
    const r = (d as Record<string, unknown>).reason ?? (d as Record<string, unknown>).message;
    return { reason: typeof r === "string" && r ? r : null };
  }
  return null;
}

const KIND_GROUP: Record<string, string> = {
  provider: "Providers",
  extension: "Extensions",
  library: "Libraries",
  docs: "Docs",
};

/** Plugins grouped by category (or by kind when they have none), groups and names sorted. */
export function groupPlugins(plugins: unknown): [string, InstalledPlugin[]][] {
  const list = (Array.isArray(plugins) ? plugins : []).filter(
    (p): p is InstalledPlugin =>
      typeof p === "object" && p !== null && typeof (p as { name?: unknown }).name === "string",
  );
  const groups = new Map<string, InstalledPlugin[]>();
  for (const plugin of list) {
    const category =
      typeof plugin.category === "string" && plugin.category.trim()
        ? plugin.category.trim()
        : (lookup(KIND_GROUP, plugin.kind) ?? "Other");
    const group = groups.get(category);
    if (group) group.push(plugin);
    else groups.set(category, [plugin]);
  }
  return [...groups.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([category, items]) => [category, items.sort((a, b) => a.name.localeCompare(b.name))]);
}

/** The fields this page shows on its own; anything else is listed as it comes. */
const KNOWN = new Set([
  "name",
  "kind",
  "category",
  "enabled",
  "degraded",
  "configSchema",
  "secretDescriptors",
  "description",
  "deployerConfigurable",
  "options",
  "config",
]);

/** One short line for any JSON value. */
export function brief(value: unknown, max = 120): string {
  if (value === null || value === undefined || value === "") return "—";
  if (typeof value === "string") return value.length > max ? `${value.slice(0, max - 1)}…` : value;
  if (typeof value === "boolean") return value ? "Yes" : "No";
  if (typeof value === "number") return Number.isFinite(value) ? String(value) : "—";
  if (Array.isArray(value)) {
    const simple = value.every((v) => typeof v === "string" || typeof v === "number");
    return simple ? brief(value.join(", "), max) : `${value.length} items`;
  }
  if (typeof value === "object") {
    const n = Object.keys(value).length;
    return n === 1 ? "1 field" : `${n} fields`;
  }
  return "—";
}

/** The census fields this page does not know, for a "More" list. */
export function extraFields(plugin: InstalledPlugin): { key: string; text: string }[] {
  return Object.entries(plugin)
    .filter(([key]) => !KNOWN.has(key))
    .map(([key, value]) => ({ key, text: brief(value) }));
}

/** The secrets a plugin reads, by name: from a list of names, of `{name, description}`, or a map. */
export function secretNames(descriptors: unknown): { name: string; description: string }[] {
  const text = (v: unknown) => (typeof v === "string" ? v : "");
  if (Array.isArray(descriptors)) {
    return descriptors
      .map((d) =>
        typeof d === "string"
          ? { name: d, description: "" }
          : typeof d === "object" && d !== null
            ? {
                name: text(
                  (d as Record<string, unknown>).name ?? (d as Record<string, unknown>).key,
                ),
                description: text((d as Record<string, unknown>).description),
              }
            : { name: "", description: "" },
      )
      .filter((d) => d.name);
  }
  if (typeof descriptors === "object" && descriptors !== null) {
    return Object.entries(descriptors).map(([name, d]) => ({
      name,
      description:
        typeof d === "string"
          ? d
          : typeof d === "object" && d !== null
            ? text((d as Record<string, unknown>).description)
            : "",
    }));
  }
  return [];
}

/** The plugin's current options, when the census carries them. */
export function currentOptions(plugin: InstalledPlugin): Record<string, unknown> {
  for (const value of [plugin.options, plugin.config]) {
    if (typeof value === "object" && value !== null && !Array.isArray(value)) {
      return value as Record<string, unknown>;
    }
  }
  return {};
}

// ── what a write says ───────────────────────────────────────────────────────

/** "Takes effect on the next restart / re-bake", from the framework's answer to a write. */
export function restartNote(result: unknown): string | null {
  if (typeof result !== "object" || result === null) return null;
  const r = result as Record<string, unknown>;
  const restart =
    typeof r.restart === "object" && r.restart !== null
      ? (r.restart as Record<string, unknown>)
      : {};
  const reboot = restart.reboot === true || r.requiresReboot === true;
  const rebake = restart.rebake === true;
  if (reboot && rebake) return "Takes effect on the next restart and re-bake.";
  if (reboot) return "Takes effect on the next restart.";
  if (rebake) return "Takes effect on the next re-bake.";
  return null;
}

const ACTION: Record<string, string> = {
  enable: "Enabled",
  disable: "Disabled",
  config: "Configured",
  add: "Added",
  remove: "Removed",
};

/** `0 add` and `0 remove` are verbs of their own; the rest are `0 plugin <action>`. */
const OWN_VERB = new Set(["add", "remove"]);

/** "Enabled @ever-zero/x", or what failed. */
export function resultTitle(last: LastResult): string {
  const plugin = typeof last.plugin === "string" && last.plugin ? ` ${last.plugin}` : "";
  const verb = OWN_VERB.has(last.action) ? `0 ${last.action}` : `0 plugin ${last.action}`;
  if (!last.ok) return `\`${verb}\`${plugin} failed`;
  return `${lookup(ACTION, last.action) ?? last.action}${plugin}`;
}

// ── the catalogue ───────────────────────────────────────────────────────────

/** Whether `query` matches an entry's names, group or description (case-insensitive). */
function matches(query: string, ...fields: (string | string[])[]): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  return fields.flat().some((f) => f.toLowerCase().includes(q));
}

/**
 * What a project can still add, grouped the way the catalogue groups it: packages that are
 * addable and not installed, filtered by `query`. Groups keep the catalogue's order of first
 * appearance sorted by name; packages sort by their short name.
 */
export function addablePlugins(
  catalog: Catalog | undefined,
  query = "",
): [string, CatalogPlugin[]][] {
  const groups = new Map<string, CatalogPlugin[]>();
  for (const p of catalog?.plugins ?? []) {
    if (!p.addable || p.installed) continue;
    if (!matches(query, p.name, p.package, p.aliases, p.group, p.description)) continue;
    const group = groups.get(p.group);
    if (group) group.push(p);
    else groups.set(p.group, [p]);
  }
  return [...groups.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([group, items]) => [group, items.sort((a, b) => a.name.localeCompare(b.name))]);
}

/** Added packages the census cannot list (no plugin manifest), by name: removed from here. */
export function declaredOnly(catalog: Catalog | undefined): CatalogPlugin[] {
  return (catalog?.plugins ?? [])
    .filter((p) => p.declared_only === true)
    .sort((a, b) => a.name.localeCompare(b.name));
}

/** Whether `name` is a package of the catalogue, which the platform may remove. */
export function removable(catalog: Catalog | undefined, name: string): boolean {
  return (catalog?.plugins ?? []).some((p) => p.package === name && p.addable);
}

const RANK_ORDER: Record<string, number> = { default: 0, recommended: 1, optional: 2 };

/** Catalogued skills, the catalogue's recommended first, filtered by `query`. */
export function catalogSkills(catalog: Catalog | undefined, query = ""): CatalogSkill[] {
  return (catalog?.skills ?? [])
    .filter((s) => matches(query, s.name, s.family, s.description, s.when))
    .sort(
      (a, b) =>
        (lookup(RANK_ORDER, a.rank) ?? 3) - (lookup(RANK_ORDER, b.rank) ?? 3) ||
        a.name.localeCompare(b.name),
    );
}

const RANK_LABEL: Record<string, string> = {
  default: "Default",
  recommended: "Recommended",
  optional: "Optional",
};

export function rankLabel(rank: unknown): string | null {
  return lookup(RANK_LABEL, rank) ?? null;
}

// ── the options form ────────────────────────────────────────────────────────

export type FieldKind = "string" | "number" | "integer" | "boolean" | "enum" | "json";

export interface FormField {
  key: string;
  label: string;
  description: string;
  kind: FieldKind;
  required: boolean;
  /** For `enum`: the allowed values, as the schema has them. */
  choices: (string | number | boolean)[];
  /** The field names a secret: its value belongs in Secrets, never here. */
  secret: boolean;
  minimum: number | null;
  maximum: number | null;
  default: unknown;
}

/** A form of simple fields, or one JSON object when the schema is more than that. */
export type Form = { kind: "fields"; fields: FormField[] } | { kind: "json" };

const SECRETISH = /(secret|token|password|passphrase|credential|api[-_]?key|private[-_]?key)/i;

function object(value: unknown): Record<string, unknown> | null {
  return typeof value === "object" && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

/** `"string"`, or the one non-null type of `["string", "null"]`. */
function typeOf(schema: Record<string, unknown>): string | null {
  const t = schema.type;
  if (typeof t === "string") return t;
  if (Array.isArray(t)) {
    const real = t.filter((x) => x !== "null");
    return real.length === 1 && typeof real[0] === "string" ? real[0] : null;
  }
  return null;
}

function fieldOf(key: string, raw: unknown, required: boolean): FormField {
  const s = object(raw) ?? {};
  const choices = Array.isArray(s.enum)
    ? s.enum.filter(
        (v): v is string | number | boolean =>
          typeof v === "string" || typeof v === "number" || typeof v === "boolean",
      )
    : [];
  const type = typeOf(s);
  const kind: FieldKind =
    choices.length > 0 && Array.isArray(s.enum) && choices.length === s.enum.length
      ? "enum"
      : type === "string" || type === "number" || type === "integer" || type === "boolean"
        ? type
        : "json";
  const title = typeof s.title === "string" && s.title ? s.title : key;
  return {
    key,
    label: title,
    description: typeof s.description === "string" ? s.description : "",
    kind,
    required,
    choices,
    secret:
      kind === "string" &&
      (s.writeOnly === true ||
        s.format === "password" ||
        s["x-secret"] === true ||
        SECRETISH.test(key) ||
        SECRETISH.test(title)),
    minimum: typeof s.minimum === "number" ? s.minimum : null,
    maximum: typeof s.maximum === "number" ? s.maximum : null,
    default: s.default,
  };
}

/**
 * The form for a plugin's `configSchema`: a JSON-Schema object whose properties are strings,
 * numbers, booleans or enums becomes fields (a property that is anything more is edited as JSON
 * on its own); any other schema, or none, is one JSON object.
 */
export function formFor(schema: unknown): Form {
  const s = object(schema);
  const properties = s ? object(s.properties) : null;
  if (!s || !properties || (s.type !== undefined && typeOf(s) !== "object"))
    return { kind: "json" };
  const required = new Set(
    Array.isArray(s.required) ? s.required.filter((r) => typeof r === "string") : [],
  );
  const fields = Object.entries(properties).map(([key, raw]) =>
    fieldOf(key, raw, required.has(key)),
  );
  return fields.length > 0 ? { kind: "fields", fields } : { kind: "json" };
}

/** A value as the form's text: strings as they are, booleans `true`/`false`, the rest as JSON. */
function asText(field: FormField, value: unknown): string {
  if (value === undefined || value === null) return "";
  if (field.kind === "json") return JSON.stringify(value, null, 2);
  if (typeof value === "string") return value;
  if (typeof value === "number" || typeof value === "boolean") return String(value);
  return "";
}

/** The form's starting text: the current options, else the schema's defaults. */
export function initialValues(
  form: Form,
  current: Record<string, unknown>,
): Record<string, string> {
  if (form.kind === "json") return { "": JSON.stringify(current, null, 2) };
  return Object.fromEntries(
    form.fields.map((f) => [f.key, asText(f, f.key in current ? current[f.key] : f.default)]),
  );
}

export type Parsed =
  | { ok: true; options: Record<string, unknown> }
  | { ok: false; errors: Record<string, string> };

/** The options object to send, or what is wrong with each field (`""` = the whole JSON). */
export function toOptions(form: Form, values: Record<string, string>): Parsed {
  if (form.kind === "json") {
    const text = (values[""] ?? "").trim() || "{}";
    try {
      const parsed: unknown = JSON.parse(text);
      return object(parsed)
        ? { ok: true, options: parsed as Record<string, unknown> }
        : { ok: false, errors: { "": "Options are one JSON object: { … }." } };
    } catch {
      return { ok: false, errors: { "": "That is not valid JSON." } };
    }
  }
  const options: Record<string, unknown> = {};
  const errors: Record<string, string> = {};
  for (const field of form.fields) {
    const raw = values[field.key] ?? "";
    if (!raw.trim()) {
      if (field.required) errors[field.key] = "Required.";
      continue;
    }
    switch (field.kind) {
      case "string":
        options[field.key] = raw;
        break;
      case "boolean":
        options[field.key] = raw === "true";
        break;
      case "enum": {
        const choice = field.choices.find((c) => String(c) === raw);
        if (choice === undefined) errors[field.key] = "Pick one of the listed values.";
        else options[field.key] = choice;
        break;
      }
      case "number":
      case "integer": {
        const n = Number(raw.trim());
        if (!Number.isFinite(n)) errors[field.key] = "Enter a number.";
        else if (field.kind === "integer" && !Number.isInteger(n))
          errors[field.key] = "Enter a whole number.";
        else if (field.minimum !== null && n < field.minimum)
          errors[field.key] = `At least ${field.minimum}.`;
        else if (field.maximum !== null && n > field.maximum)
          errors[field.key] = `At most ${field.maximum}.`;
        else options[field.key] = n;
        break;
      }
      default:
        try {
          options[field.key] = JSON.parse(raw);
        } catch {
          errors[field.key] = "That is not valid JSON.";
        }
    }
  }
  return Object.keys(errors).length > 0 ? { ok: false, errors } : { ok: true, options };
}

/** A secret the project has, as `GET /v1/secrets` lists it (names only; never values). */
export interface BoundSecret {
  name: string;
  environment: string;
}

/**
 * Where each name a plugin reads is set (R83): name → the environments that hold it. A name no
 * environment holds is unbound; `undefined` means the listing could not be read (no
 * `secrets:read`), so no status is shown.
 */
export function boundEnvironments(
  listing: { secrets: BoundSecret[] } | undefined,
  /** The team's own secrets, which a project inherits for any name it does not set. */
  team?: { secrets: BoundSecret[] },
): Map<string, string[]> | undefined {
  if (!listing) return undefined;
  const out = new Map<string, string[]>();
  const add = (s: BoundSecret, label: string) => {
    const envs = out.get(s.name) ?? [];
    if (!envs.includes(label)) envs.push(label);
    out.set(s.name, envs);
  };
  for (const s of listing.secrets) add(s, s.environment);
  for (const s of team?.secrets ?? []) {
    if (!out.has(s.name) || !(out.get(s.name) ?? []).includes(s.environment))
      add(s, `${s.environment} (team)`);
  }
  return out;
}
