/**
 * The canonical form of a workflow document and its hash, byte for byte the server's
 * (`crates/contracts/flow/src/doc.rs`, `Document::canonical`): both are checked against the
 * fixtures of `crates/contracts/flow/fixtures/canonical/`.
 *
 * - object keys sorted (every key is printable ASCII, so code unit order is byte order); no
 *   insignificant whitespace;
 * - a member whose value is `null` is left out, and so are the document's optional parts when
 *   absent or empty (`description`, `inputs`, `settings`, `triggers`, `edges`, a step's `with`, a
 *   trigger's `filter`, an input's `required: false` and empty `values`, empty `settings.hosts`).
 *   A part is judged empty before its `null` members are dropped, as the server does: a `with`
 *   of only `null` members is written `{}`;
 * - durations without leading zeros (`0030s` is `30s`);
 * - `edges` sorted by `(from, to, when)`; every other array in document order;
 * - strings escaped as JSON does: `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t`, other control
 *   characters as `\u00xx` in lower case; everything else written as UTF-8.
 *
 * `hash` is the lower-case hex SHA-256 of the canonical bytes.
 */

import {
  canonicalDuration,
  compareText,
  type Edge,
  type FlowDocument,
  type Input,
  type Json,
  type JsonObject,
  type Settings,
  type Step,
  type Trigger,
} from "./document";

// The reader sorts object keys the same way, so it lives there now.
export { compareText } from "./document";

/** `value` with every `null` object member left out, at every depth (array items are kept). */
function dropNulls(value: Json): Json {
  if (Array.isArray(value)) return value.map(dropNulls);
  if (value !== null && typeof value === "object") {
    const out: [string, Json][] = [];
    for (const [key, item] of Object.entries(value)) {
      if (item !== null) out.push([key, dropNulls(item)]);
    }
    return Object.fromEntries(out);
  }
  return value;
}

function inputValue(input: Input): JsonObject {
  const out: JsonObject = { type: input.type };
  if (input.required === true) out.required = true;
  if (input.description !== undefined) out.description = input.description;
  if (input.default !== undefined && input.default !== null) out.default = input.default;
  if (input.values !== undefined && input.values.length > 0) out.values = input.values;
  return out;
}

function settingsValue(settings: Settings): JsonObject | undefined {
  const out: JsonObject = {};
  if (settings.concurrency !== undefined) out.concurrency = settings.concurrency;
  if (settings.timeout !== undefined) out.timeout = canonicalDuration(settings.timeout);
  if (settings.hosts !== undefined && settings.hosts.length > 0) out.hosts = settings.hosts;
  return Object.keys(out).length > 0 ? out : undefined;
}

function triggerValue(trigger: Trigger): JsonObject {
  const out: JsonObject = { kind: trigger.kind };
  if (trigger.filter !== undefined && Object.keys(trigger.filter).length > 0) {
    out.filter = trigger.filter;
  }
  if (trigger.debounce !== undefined) out.debounce = canonicalDuration(trigger.debounce);
  if (trigger.hold !== undefined) out.hold = trigger.hold;
  return out;
}

function stepValue(step: Step): JsonObject {
  const out: JsonObject = { kind: step.kind };
  if (step.name !== undefined) out.name = step.name;
  if (step.on !== undefined) out.on = { ...step.on } as JsonObject;
  if (step.with !== undefined && Object.keys(step.with).length > 0) out.with = step.with;
  if (step.timeout !== undefined) out.timeout = canonicalDuration(step.timeout);
  if (step.retry !== undefined) {
    const retry: JsonObject = { attempts: step.retry.attempts };
    if (step.retry.backoff !== undefined) retry.backoff = canonicalDuration(step.retry.backoff);
    out.retry = retry;
  }
  if (step.layout !== undefined) out.layout = { x: step.layout.x, y: step.layout.y };
  return out;
}

function compareEdges(a: Edge, b: Edge): number {
  return compareText(a.from, b.from) || compareText(a.to, b.to) || compareText(a.when, b.when);
}

function mapValues<T>(map: { [key: string]: T }, write: (item: T) => Json): JsonObject {
  return Object.fromEntries(Object.entries(map).map(([key, item]) => [key, write(item)]));
}

/** The document as its canonical JSON value (keys in any order; {@link canonicalText} sorts). */
export function toValue(document: FlowDocument): JsonObject {
  const out: JsonObject = { schema: document.schema, name: document.name };
  if (document.description !== undefined) out.description = document.description;
  if (document.inputs !== undefined && Object.keys(document.inputs).length > 0) {
    out.inputs = mapValues(document.inputs, inputValue);
  }
  const settings = document.settings === undefined ? undefined : settingsValue(document.settings);
  if (settings !== undefined) out.settings = settings;
  if (document.triggers !== undefined && document.triggers.length > 0) {
    out.triggers = document.triggers.map(triggerValue);
  }
  out.steps = mapValues(document.steps, stepValue);
  if (document.edges !== undefined && document.edges.length > 0) {
    out.edges = [...document.edges]
      .sort(compareEdges)
      .map((e) => ({ from: e.from, to: e.to, when: e.when }));
  }
  return dropNulls(out) as JsonObject;
}

function writeString(text: string): string {
  let out = '"';
  for (const c of text) {
    const code = c.codePointAt(0) ?? 0;
    if (c === '"') out += '\\"';
    else if (c === "\\") out += "\\\\";
    else if (c === "\b") out += "\\b";
    else if (c === "\f") out += "\\f";
    else if (c === "\n") out += "\\n";
    else if (c === "\r") out += "\\r";
    else if (c === "\t") out += "\\t";
    else if (code < 0x20) out += `\\u${code.toString(16).padStart(4, "0")}`;
    else out += c;
  }
  return `${out}"`;
}

function writeValue(value: Json): string {
  if (value === null) return "null";
  if (typeof value === "boolean") return value ? "true" : "false";
  // An integer (the reader refuses anything else); `-0` is written `0`, as the server does.
  if (typeof value === "number") return Object.is(value, -0) ? "0" : String(value);
  if (typeof value === "string") return writeString(value);
  if (Array.isArray(value)) return `[${value.map(writeValue).join(",")}]`;
  const members = Object.entries(value)
    .filter(([, item]) => item !== null)
    .sort(([a], [b]) => compareText(a, b));
  return `{${members.map(([key, item]) => `${writeString(key)}:${writeValue(item)}`).join(",")}}`;
}

/** The canonical text of any JSON value: keys sorted, `null` members left out, no whitespace. */
export function canonicalJson(value: Json): string {
  return writeValue(value);
}

/** The document's canonical text. */
export function canonicalText(document: FlowDocument): string {
  return writeValue(toValue(document));
}

/** The document's canonical bytes (UTF-8). */
export function canonicalBytes(document: FlowDocument): Uint8Array<ArrayBuffer> {
  return new TextEncoder().encode(canonicalText(document));
}

/** The lower-case hex SHA-256 of `bytes`. */
export async function hashBytes(bytes: Uint8Array<ArrayBuffer>): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
}

/** The document's hash: the lower-case hex SHA-256 of its canonical bytes. */
export function hash(document: FlowDocument): Promise<string> {
  return hashBytes(canonicalBytes(document));
}
