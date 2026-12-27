/**
 * The workflow document `ever-flow/v1` (spec 082): its types, and reading one from a JSON value
 * as the server reads it (`crates/contracts/flow/src/doc.rs`, `from_value`): the same refusals
 * (floats, integers past 2^53, keys that are not printable ASCII of 1 to 64 bytes or that hold
 * `{{`, NUL, nesting deeper than 32, unknown fields, wrong types) at the same paths. The words of
 * a refusal are this reader's own; the server's are authoritative. Both report at most 50
 * problems, the first ones, finding them in the same order: an object's keys in code point order.
 *
 * A JSON value cannot tell `1.0` or `1e2` from an integer, nor keep an integer past 2^53 exact:
 * text the server refuses for those reads here. The editors load documents the server stored,
 * which hold neither.
 */

export const SCHEMA = "ever-flow/v1";
/** The largest integer, in size, a document may hold. */
export const MAX_INTEGER = 2 ** 53;
/** The longest object key, in bytes. */
export const MAX_KEY_BYTES = 64;
/** How deep values may nest. */
const MAX_DEPTH = 32;
/** The most problems one read reports. */
const MAX_PROBLEMS = 50;

export type Json = null | boolean | number | string | Json[] | JsonObject;
export type JsonObject = { [key: string]: Json };

export type InputType =
  | "string"
  | "number"
  | "boolean"
  | "enum"
  | "resource"
  | "environment"
  | "node"
  | "project";
export type Concurrency = "queue" | "one_at_a_time" | "skip_while_running";
export type HoldRule = "release" | "drop";
export type When = "success" | "failure" | "always" | "true" | "false";
export type TargetKind = "resource" | "node" | "environment" | "project";

export interface Input {
  type: InputType;
  required?: boolean;
  description?: string;
  default?: Json;
  values?: string[];
}

export interface Settings {
  concurrency?: Concurrency;
  timeout?: string;
  hosts?: string[];
}

export interface Trigger {
  kind: string;
  filter?: JsonObject;
  debounce?: string;
  hold?: HoldRule;
}

/** What a step acts on: exactly one kind of target, by id or by placeholder. */
export type Target = { [kind in TargetKind]?: string };

export interface Retry {
  attempts: number;
  backoff?: string;
}

export interface Layout {
  x: number;
  y: number;
}

export interface Step {
  kind: string;
  name?: string;
  on?: Target;
  with?: JsonObject;
  timeout?: string;
  retry?: Retry;
  layout?: Layout;
}

export interface Edge {
  from: string;
  to: string;
  when: When;
}

export interface FlowDocument {
  schema: typeof SCHEMA;
  name: string;
  description?: string;
  inputs?: { [name: string]: Input };
  settings?: Settings;
  triggers?: Trigger[];
  steps: { [id: string]: Step };
  edges?: Edge[];
}

/** What makes a value not a document: a code, where (a JSON pointer) and why. */
export interface Problem {
  code: string;
  path: string;
  message: string;
}

export type ReadResult = { ok: true; document: FlowDocument } | { ok: false; problems: Problem[] };

const INPUT_TYPES: readonly string[] = [
  "string",
  "number",
  "boolean",
  "enum",
  "resource",
  "environment",
  "node",
  "project",
];
const CONCURRENCY: readonly string[] = ["queue", "one_at_a_time", "skip_while_running"];
const HOLD: readonly string[] = ["release", "drop"];
const WHEN: readonly string[] = ["success", "failure", "always", "true", "false"];
const TARGETS: readonly string[] = ["resource", "node", "environment", "project"];
const TOP_LEVEL: readonly string[] = [
  "schema",
  "name",
  "description",
  "inputs",
  "settings",
  "triggers",
  "steps",
  "edges",
];

/** `map[key]` when `map` holds it as its own (never a prototype's) member. */
export function own<T>(map: { [key: string]: T } | undefined, key: string): T | undefined {
  return map !== undefined && Object.hasOwn(map, key) ? map[key] : undefined;
}

/** A JSON pointer of `tokens`. */
export function pointer(tokens: readonly string[]): string {
  return tokens.map((t) => `/${t.replaceAll("~", "~0").replaceAll("/", "~1")}`).join("");
}

export function isObject(value: unknown): value is { [key: string]: unknown } {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/** Whether `key` may be an object key in a document: printable ASCII, 1 to 64 bytes. */
export function keyIsValid(key: string): boolean {
  return key.length > 0 && key.length <= MAX_KEY_BYTES && /^[\x20-\x7e]+$/.test(key);
}

/** A UTF-16 surrogate with no partner: text no JSON reader of the server keeps. */
const LONE_SURROGATE = /[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/;

/** Whether `text` is a duration as documents write it: 1 to 9 digits and one of s, m, h, d. */
export function isDuration(text: string): boolean {
  return /^[0-9]{1,9}[smhd]$/.test(text);
}

/** A duration's canonical text: leading zeros dropped (`0030s` is `30s`). */
export function canonicalDuration(text: string): string {
  return isDuration(text) ? `${Number.parseInt(text.slice(0, -1), 10)}${text.slice(-1)}` : text;
}

const UNIT_SECONDS: { readonly [unit: string]: number } = { s: 1, m: 60, h: 3_600, d: 86_400 };

/** How many seconds a duration lasts (`20m` is 1200), or `undefined` for text that is not one. */
export function durationSeconds(text: string): number | undefined {
  const unit = UNIT_SECONDS[text.slice(-1)];
  if (!isDuration(text) || unit === undefined) return undefined;
  return Number.parseInt(text.slice(0, -1), 10) * unit;
}

/** Code point order, as Rust compares `str` (UTF-8 byte order); UTF-16 order differs past U+FFFF. */
export function compareText(a: string, b: string): number {
  const left = Array.from(a);
  const right = Array.from(b);
  for (let i = 0; i < Math.min(left.length, right.length); i += 1) {
    const x = left[i]?.codePointAt(0) ?? 0;
    const y = right[i]?.codePointAt(0) ?? 0;
    if (x !== y) return x - y;
  }
  return left.length - right.length;
}

/**
 * `value`'s members in code point order, the order the server's reader finds their problems in:
 * `Object.entries` puts integer-like keys first, in numeric order (`9` before `10`), where the
 * server's reader has `10` first.
 */
function inOrder(value: { [key: string]: unknown }): [string, unknown][] {
  return Object.entries(value).sort(([a], [b]) => compareText(a, b));
}

/** Adds a problem, unless the read has `MAX_PROBLEMS` already: the first ones, in order. */
function report(problems: Problem[], path: string, message: string): void {
  if (problems.length < MAX_PROBLEMS) problems.push({ code: "schema", path, message });
}

/** Every place `value` breaks the canonical form's rules on values (`scan`). */
function scan(value: unknown, path: string, depth: number, problems: Problem[]): void {
  if (problems.length >= MAX_PROBLEMS) return;
  const refuse = (message: string, at = path) => report(problems, at, message);
  if (depth > MAX_DEPTH) {
    refuse(`values nest deeper than ${MAX_DEPTH} levels`);
    return;
  }
  if (value === null || typeof value === "boolean") return;
  if (typeof value === "number") {
    // The server reads `-0` as a float, as every number with a fraction or an exponent.
    if (!Number.isInteger(value) || Object.is(value, -0)) {
      const shown = Object.is(value, -0) ? "-0" : String(value);
      refuse(`${shown} is not an integer; documents hold integers only (write a duration or text)`);
    } else if (Math.abs(value) > MAX_INTEGER) {
      refuse(`${value} is larger than 2^53; documents hold integers up to 2^53`);
    }
    return;
  }
  if (typeof value === "string") {
    if (value.includes("\0")) refuse("text may not hold a NUL character");
    else if (LONE_SURROGATE.test(value)) refuse("text may not hold a lone surrogate");
    return;
  }
  if (Array.isArray(value)) {
    value.forEach((item, index) => {
      scan(item, `${path}/${index}`, depth + 1, problems);
    });
    return;
  }
  if (isObject(value)) {
    for (const [key, item] of inOrder(value)) {
      if (problems.length >= MAX_PROBLEMS) return;
      const here = `${path}${pointer([key])}`;
      if (!keyIsValid(key)) {
        refuse(`keys are printable ASCII of 1 to ${MAX_KEY_BYTES} bytes: \`${key}\` is not`, here);
      } else if (key.includes("{{")) {
        refuse("a key may not hold a placeholder or variable syntax (`{{`, `${{`)", here);
      }
      scan(item, here, depth + 1, problems);
    }
    return;
  }
  refuse("not a JSON value");
}

/** Why a part failed to read, at the path of the object that holds it (as the server says). */
class Refusal extends Error {}

function fail(message: string): never {
  throw new Refusal(message);
}

/** The members of `value`, refusing any not in `allowed`. */
function members(value: unknown, what: string, allowed: readonly string[]): Map<string, unknown> {
  if (!isObject(value)) fail(`${what} is an object`);
  const out = new Map<string, unknown>();
  for (const [key, item] of inOrder(value)) {
    if (!allowed.includes(key)) fail(`unknown field \`${key}\``);
    out.set(key, item);
  }
  return out;
}

function text(value: unknown, field: string): string {
  if (typeof value !== "string") fail(`\`${field}\` is text`);
  return value;
}

/** An optional member: absent or `null` is none. */
function optional<T>(
  fields: Map<string, unknown>,
  field: string,
  read: (v: unknown) => T,
): T | undefined {
  const value = fields.get(field);
  return value === undefined || value === null ? undefined : read(value);
}

/** A member with a default: absent is the default, `null` is refused (as the server does). */
function defaulted<T>(
  fields: Map<string, unknown>,
  field: string,
  read: (v: unknown) => T,
): T | undefined {
  if (!fields.has(field)) return undefined;
  const value = fields.get(field);
  if (value === null) fail(`\`${field}\` may not be null`);
  return read(value);
}

function required(fields: Map<string, unknown>, field: string): unknown {
  if (!fields.has(field)) fail(`missing field \`${field}\``);
  return fields.get(field);
}

function oneOf<T extends string>(value: unknown, field: string, allowed: readonly string[]): T {
  if (typeof value !== "string" || !allowed.includes(value)) {
    fail(`\`${field}\` is one of ${allowed.join(", ")}`);
  }
  return value as T;
}

function duration(value: unknown, field: string): string {
  const t = text(value, field);
  if (!isDuration(t))
    fail(`\`${t}\` is not a duration (digits and one of s, m, h, d: \`30s\`, \`2h\`)`);
  return t;
}

function texts(value: unknown, field: string): string[] {
  if (!Array.isArray(value)) fail(`\`${field}\` is a list`);
  return value.map((item) => text(item, field));
}

function object(value: unknown, field: string): JsonObject {
  if (!isObject(value)) fail(`\`${field}\` is an object`);
  return value as JsonObject;
}

function integer(value: unknown, field: string, min: number, max: number): number {
  if (typeof value !== "number" || !Number.isInteger(value) || value < min || value > max) {
    fail(`\`${field}\` is an integer from ${min} to ${max}`);
  }
  return value;
}

function readInput(value: unknown): Input {
  const f = members(value, "an input", ["type", "required", "description", "default", "values"]);
  const input: Input = { type: oneOf<InputType>(required(f, "type"), "type", INPUT_TYPES) };
  const isRequired = defaulted(f, "required", (v) => {
    if (typeof v !== "boolean") fail("`required` is true or false");
    return v;
  });
  if (isRequired !== undefined) input.required = isRequired;
  const description = optional(f, "description", (v) => text(v, "description"));
  if (description !== undefined) input.description = description;
  const fallback = optional(f, "default", (v) => v as Json);
  if (fallback !== undefined) input.default = fallback;
  const values = defaulted(f, "values", (v) => texts(v, "values"));
  if (values !== undefined) input.values = values;
  return input;
}

function readSettings(value: unknown): Settings {
  const f = members(value, "`settings`", ["concurrency", "timeout", "hosts"]);
  const settings: Settings = {};
  const concurrency = optional(f, "concurrency", (v) =>
    oneOf<Concurrency>(v, "concurrency", CONCURRENCY),
  );
  if (concurrency !== undefined) settings.concurrency = concurrency;
  const timeout = optional(f, "timeout", (v) => duration(v, "timeout"));
  if (timeout !== undefined) settings.timeout = timeout;
  const hosts = defaulted(f, "hosts", (v) => texts(v, "hosts"));
  if (hosts !== undefined) settings.hosts = hosts;
  return settings;
}

function readTrigger(value: unknown): Trigger {
  const f = members(value, "a trigger", ["kind", "filter", "debounce", "hold"]);
  const trigger: Trigger = { kind: text(required(f, "kind"), "kind") };
  const filter = defaulted(f, "filter", (v) => object(v, "filter"));
  if (filter !== undefined) trigger.filter = filter;
  const debounce = optional(f, "debounce", (v) => duration(v, "debounce"));
  if (debounce !== undefined) trigger.debounce = debounce;
  const hold = optional(f, "hold", (v) => oneOf<HoldRule>(v, "hold", HOLD));
  if (hold !== undefined) trigger.hold = hold;
  return trigger;
}

function readTarget(value: unknown): Target {
  if (!isObject(value)) fail("`on` is an object of one target");
  const entries = Object.entries(value);
  const [first] = entries;
  if (entries.length !== 1 || first === undefined) fail("`on` names exactly one target");
  const [kind, id] = first;
  const which = oneOf<TargetKind>(kind, "on", TARGETS);
  return { [which]: text(id, kind) };
}

function readRetry(value: unknown): Retry {
  const f = members(value, "`retry`", ["attempts", "backoff"]);
  const retry: Retry = { attempts: integer(required(f, "attempts"), "attempts", 0, 2 ** 32 - 1) };
  const backoff = optional(f, "backoff", (v) => duration(v, "backoff"));
  if (backoff !== undefined) retry.backoff = backoff;
  return retry;
}

function readLayout(value: unknown): Layout {
  const f = members(value, "`layout`", ["x", "y"]);
  return {
    x: integer(required(f, "x"), "x", -MAX_INTEGER, MAX_INTEGER),
    y: integer(required(f, "y"), "y", -MAX_INTEGER, MAX_INTEGER),
  };
}

function readStep(value: unknown): Step {
  const f = members(value, "a step", ["kind", "name", "on", "with", "timeout", "retry", "layout"]);
  const step: Step = { kind: text(required(f, "kind"), "kind") };
  const name = optional(f, "name", (v) => text(v, "name"));
  if (name !== undefined) step.name = name;
  const on = optional(f, "on", readTarget);
  if (on !== undefined) step.on = on;
  const given = defaulted(f, "with", (v) => object(v, "with"));
  if (given !== undefined) step.with = given;
  const timeout = optional(f, "timeout", (v) => duration(v, "timeout"));
  if (timeout !== undefined) step.timeout = timeout;
  const retry = optional(f, "retry", readRetry);
  if (retry !== undefined) step.retry = retry;
  const layout = optional(f, "layout", readLayout);
  if (layout !== undefined) step.layout = layout;
  return step;
}

function readEdge(value: unknown): Edge {
  const f = members(value, "an edge", ["from", "to", "when"]);
  return {
    from: text(required(f, "from"), "from"),
    to: text(required(f, "to"), "to"),
    when: oneOf<When>(required(f, "when"), "when", WHEN),
  };
}

/** Reads one part; a refusal becomes a problem at `path`. */
function part<T>(
  value: unknown,
  path: string,
  read: (v: unknown) => T,
  problems: Problem[],
): T | undefined {
  try {
    return read(value);
  } catch (e) {
    if (!(e instanceof Refusal)) throw e;
    report(problems, path, e.message);
    return undefined;
  }
}

/** A map part (`inputs`, `steps`): absent or `null` is empty, and so is each `null` item. */
function partMap<T>(
  value: unknown,
  field: string,
  read: (v: unknown) => T,
  problems: Problem[],
): { [key: string]: T } {
  const out: [string, T][] = [];
  if (value === undefined || value === null) return {};
  if (!isObject(value)) {
    report(problems, pointer([field]), `\`${field}\` is an object`);
    return {};
  }
  for (const [key, item] of inOrder(value)) {
    if (item === null) continue;
    const parsed = part(item, pointer([field, key]), read, problems);
    if (parsed !== undefined) out.push([key, parsed]);
  }
  return Object.fromEntries(out);
}

/** A list part (`triggers`, `edges`): absent or `null` is empty. */
function partList<T>(
  value: unknown,
  field: string,
  read: (v: unknown) => T,
  problems: Problem[],
): T[] {
  if (value === undefined || value === null) return [];
  if (!Array.isArray(value)) {
    report(problems, pointer([field]), `\`${field}\` is a list`);
    return [];
  }
  const out: T[] = [];
  value.forEach((item, index) => {
    const parsed = part(item, pointer([field, String(index)]), read, problems);
    if (parsed !== undefined) out.push(parsed);
  });
  return out;
}

/** Reads a document from a JSON value, as the server's `from_value` does. */
export function readDocument(value: unknown): ReadResult {
  const problems: Problem[] = [];
  scan(value, "", 0, problems);
  if (problems.length > 0) return { ok: false, problems };
  if (!isObject(value)) {
    return {
      ok: false,
      problems: [{ code: "schema", path: "", message: "a workflow document is an object" }],
    };
  }
  for (const [key] of inOrder(value)) {
    if (!TOP_LEVEL.includes(key)) report(problems, pointer([key]), `unknown field \`${key}\``);
  }
  const top = new Map(Object.entries(value));
  if (!top.has("schema")) {
    report(problems, "", `missing field \`schema\` ("${SCHEMA}")`);
  } else if (top.get("schema") !== SCHEMA) {
    report(problems, "/schema", `\`schema\` is "${SCHEMA}"`);
  }
  let name = "";
  if (!top.has("name")) {
    report(problems, "", "missing field `name`");
  } else if (typeof top.get("name") === "string") {
    name = top.get("name") as string;
  } else {
    report(problems, "/name", "`name` is text");
  }
  const rawDescription = top.get("description");
  let description: string | undefined;
  if (typeof rawDescription === "string") description = rawDescription;
  else if (rawDescription !== undefined && rawDescription !== null) {
    report(problems, "/description", "`description` is text");
  }
  const inputs = partMap(top.get("inputs"), "inputs", readInput, problems);
  const rawSettings = top.get("settings");
  const settings =
    rawSettings === undefined || rawSettings === null
      ? undefined
      : part(rawSettings, "/settings", readSettings, problems);
  const triggers = partList(top.get("triggers"), "triggers", readTrigger, problems);
  if (!top.has("steps")) report(problems, "", "missing field `steps`");
  const steps = partMap(top.get("steps"), "steps", readStep, problems);
  const edges = partList(top.get("edges"), "edges", readEdge, problems);
  if (problems.length > 0) return { ok: false, problems };
  const document: FlowDocument = { schema: SCHEMA, name, steps };
  if (description !== undefined) document.description = description;
  if (Object.keys(inputs).length > 0) document.inputs = inputs;
  if (settings !== undefined) document.settings = settings;
  if (triggers.length > 0) document.triggers = triggers;
  if (edges.length > 0) document.edges = edges;
  return { ok: true, document };
}
