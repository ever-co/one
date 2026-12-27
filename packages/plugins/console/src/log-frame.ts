/**
 * The relay's `log` frame (R60): a structured `entry` inline, or a string in `data`, which is
 * either a job event `{name, data}` as JSON or a log line. A log line comes as plain JSON, or as
 * base64 over JSON from the framework's codec (`encodeLogFrame`), so both are read. Agents send the
 * event's name in `entry` and its facts in `data` until every relay reads the R60 shape (the relay
 * turns those into events); they are still read here too. Anything else is dropped.
 */

/** A structured log line (the framework's `LogEntry`): the fields the console shows. */
export interface LogEntry {
  timestamp: string;
  level: string;
  source: string;
  message?: string;
  [field: string]: unknown;
}

export type ConsoleLog =
  | { kind: "event"; name: string; data: Record<string, unknown> }
  | { kind: "entry"; entry: LogEntry };

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function asEntry(value: unknown): LogEntry | null {
  return isObject(value) &&
    typeof value.level === "string" &&
    typeof value.source === "string" &&
    typeof value.timestamp === "string"
    ? (value as LogEntry)
    : null;
}

/** The framework's codec: a value as base64 over UTF-8 JSON; `null` when `data` is not that. */
function fromBase64Json(data: string): unknown {
  try {
    const bytes = Uint8Array.from(atob(data), (c) => c.charCodeAt(0));
    return JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
  } catch {
    return null;
  }
}

/** A `log` frame as an event or a log line; `null` when it carries neither. */
export function decodeLogFrame(frame: Record<string, unknown>): ConsoleLog | null {
  const inline = asEntry(frame.entry);
  if (inline) return { kind: "entry", entry: inline };
  if (typeof frame.data === "string") {
    let parsed: unknown;
    try {
      parsed = JSON.parse(frame.data);
    } catch {
      // Not JSON: Zero's base64 codec, which carries a log line, never an event.
      const entry = asEntry(fromBase64Json(frame.data));
      return entry ? { kind: "entry", entry } : null;
    }
    if (isObject(parsed) && typeof parsed.name === "string") {
      return { kind: "event", name: parsed.name, data: isObject(parsed.data) ? parsed.data : {} };
    }
    const entry = asEntry(parsed);
    return entry ? { kind: "entry", entry } : null;
  }
  // A runner older than R60: `{entry: <name>, data: {…}}`.
  if (typeof frame.entry === "string" && frame.entry !== "") {
    return { kind: "event", name: frame.entry, data: isObject(frame.data) ? frame.data : {} };
  }
  return null;
}

/** A log line as one terminal line: control characters (escapes, newlines) become spaces. */
export function entryLine(entry: LogEntry): string {
  const text = `[${entry.level}] ${entry.source}: ${entry.message ?? ""}`.trimEnd();
  // biome-ignore lint/suspicious/noControlCharactersInRegex: control characters are what it removes
  return text.replace(/[\u0000-\u001f\u007f-\u009f]/g, " ");
}

/** Why the platform ended a session (the `ended` event's `why`), in words. */
export function endedBecause(why: string): string {
  switch (why) {
    case "idle":
      return "nobody had watched it for a while";
    case "max-duration":
      return "it reached the longest a session may run";
    case "never-started":
      return "its runner never started";
    case "never-ready":
      return "its runner stopped before the session was ready";
    case "runner-lost":
      return "the connection to its runner was lost";
    case "ended-by-member":
      return "a member ended it";
    default:
      return "the platform ended it";
  }
}
