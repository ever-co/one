// What the server page shows of a node (spec 025 / H04): its identity, host findings, link
// history, labels and roles, the agent's release channel, and the uninstall plan. Pure: the
// page renders these, `node.test.mjs` checks them.

import type { PlanRow } from "@ever-one/ui";

/** How the node proves itself (decisions 8, 8a). */
export interface Identity {
  certified: boolean;
  certificate_until: string | null;
  revoked_at: string | null;
}

/** A host finding that counts (decision 17a). */
export interface Finding {
  probe: string;
  status: "warn" | "fail" | string;
  since: string;
  detail?: Record<string, unknown>;
}

/** One event of a server's link history. */
export interface LinkEvent {
  event: "up" | "down" | "refused" | string;
  mode: string | null;
  reason: string;
  boot: string | null;
  agent_version: string | null;
  at: string;
}

/** The release channel the agent follows and its pin (decision 15). */
export interface AgentChannel {
  channel: "stable" | "beta" | "edge" | string;
  pin: string | null;
}

/** One step of `agent.uninstall`'s plan. */
export interface UninstallStep {
  act: "remove" | "leave" | "stop" | string;
  kind: string;
  name: string;
  why: string;
}

/** A validation finding of the SSH bootstrap (`doctor`). */
export interface Check {
  check: string;
  status: "pass" | "warn" | "fail" | string;
  detail: string;
  fix?: string | null;
}

/** The bootstrap's last validation report. */
export interface Report {
  findings: Check[];
}

export type Tone = "success" | "warning" | "danger" | "info" | "neutral";

/** The identity line of the Connection section. */
export function identityView(identity: Identity | null | undefined): {
  label: string;
  tone: Tone;
  detail: string;
} {
  if (!identity) return { label: "Not reported", tone: "neutral", detail: "" };
  if (identity.revoked_at) {
    return {
      label: "Revoked",
      tone: "danger",
      detail:
        "It can never link or get a certificate again. Remove the server and add it anew to bring the machine back.",
    };
  }
  if (identity.certified) {
    return {
      label: "Node certificate",
      tone: "success",
      detail: identity.certificate_until
        ? `Proves itself on every connection; renewed before ${identity.certificate_until.slice(0, 10)}.`
        : "Proves itself on every connection.",
    };
  }
  return {
    label: "Token only",
    tone: "info",
    detail: "It gets a node certificate at its next connection.",
  };
}

const PROBES: Record<string, string> = {
  disk: "Disk space",
  inodes: "Inodes",
  clock: "Clock",
  dns: "DNS",
  engine: "Container engine",
};

/** A finding as one line: the probe's name, how bad, what it measured. */
export function findingView(f: Finding): { label: string; tone: Tone; detail: string } {
  const label = PROBES[f.probe] ?? f.probe;
  const tone: Tone = f.status === "fail" ? "danger" : "warning";
  const d = f.detail ?? {};
  let detail = "";
  if (typeof d.free_mib === "number")
    detail = `${Math.round((d.free_mib as number) / 102.4) / 10} GiB free`;
  else if (typeof d.offset_ms === "number")
    detail = `${Math.round(d.offset_ms as number) / 1000} s off Ever One's clock`;
  else if (d.answered === false) detail = "does not answer";
  else if (d.host) detail = `${String(d.host)} does not resolve`;
  return { label, tone, detail };
}

/** A link event as one line. */
export function linkEventView(e: LinkEvent): { label: string; tone: Tone; detail: string } {
  if (e.event === "up") {
    const how = e.mode === "long-poll" ? "over HTTPS (long-poll)" : "over a WebSocket";
    const proof = e.reason === "certificate" ? "with its certificate" : "with its token";
    return { label: "Connected", tone: "success", detail: `${how}, ${proof}` };
  }
  if (e.event === "refused") {
    const code = e.reason.split(":")[0] ?? "";
    const why: Record<string, string> = {
      identity: "its certificate was not accepted",
      revoked: "the node is revoked",
      replaced: "another agent process holds the link",
      version: "no protocol version in common",
      unavailable: "Ever One could not check it then",
    };
    return { label: "Refused", tone: "danger", detail: why[code] ?? e.reason };
  }
  const reason = e.reason.startsWith("bye: ") ? e.reason.slice(5) : e.reason;
  const why: Record<string, string> = {
    shutdown: "the agent stopped",
    silent: "nothing heard for 15 seconds",
    lost: "the connection dropped",
    revoked: "the node was revoked",
    protocol: "the agent broke the protocol",
    replaced: "another agent process took over",
    closed: "Ever One closed it",
  };
  return { label: "Disconnected", tone: "warning", detail: why[reason] ?? reason };
}

const NAME = /^[A-Za-z0-9]([A-Za-z0-9._-]{0,61}[A-Za-z0-9])?$/;
const PREFIX = /^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)*$/;

/** Whether `key` is a label key a person may set (Kubernetes syntax; `ever.` is Ever One's). */
export function labelKeyProblem(key: string): string | null {
  if (key.startsWith("ever.")) return `${key}: labels under ever. are set by Ever One`;
  const [prefix, name] = key.includes("/") ? key.split("/", 2) : [null, key];
  if (key.split("/").length > 2) return `${key}: one / at most`;
  if (prefix !== null && (prefix.length > 253 || !PREFIX.test(prefix)))
    return `${key}: the prefix is a DNS name`;
  if (!name || !NAME.test(name)) {
    return `${key}: up to 63 of A-Z a-z 0-9 . _ -, starting and ending with a letter or digit`;
  }
  return null;
}

/** Parses `key=value` pairs, one per line or comma-separated. */
export function parseLabels(text: string): { labels: Record<string, string> } | { error: string } {
  const labels: Record<string, string> = {};
  for (const raw of text.split(/[\n,]/)) {
    const part = raw.trim();
    if (!part) continue;
    const at = part.indexOf("=");
    if (at <= 0) return { error: `${part}: write key=value` };
    const key = part.slice(0, at).trim();
    const value = part.slice(at + 1).trim();
    const problem = labelKeyProblem(key);
    if (problem) return { error: problem };
    if (value && !NAME.test(value))
      return { error: `${key}=${value}: a value is up to 63 of A-Z a-z 0-9 . _ -` };
    labels[key] = value;
  }
  if (Object.keys(labels).length > 64) return { error: "a server carries at most 64 labels" };
  return { labels };
}

/** The change that turns `before` into `after`: a string sets, `null` removes. */
export function labelChange(
  before: Record<string, string>,
  after: Record<string, string>,
): Record<string, string | null> {
  const change: Record<string, string | null> = {};
  for (const [k, v] of Object.entries(after)) if (before[k] !== v) change[k] = v;
  for (const k of Object.keys(before)) if (!(k in after)) change[k] = null;
  return change;
}

/** `key=value` lines of `labels`, sorted. */
export function labelsText(labels: Record<string, string> | null | undefined): string {
  return Object.entries(labels ?? {})
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([k, v]) => `${k}=${v}`)
    .join("\n");
}

/** The uninstall plan as plan rows: removed is `delete`, left is `unchanged`, the stop last. */
export function uninstallRows(plan: UninstallStep[]): PlanRow[] {
  return plan
    .filter((s) => s.name !== "")
    .map((s) => ({
      action: s.act === "leave" ? "unchanged" : "delete",
      target: s.name,
      kind: s.act === "stop" ? `${s.kind} (stops last)` : s.kind,
      changes: [s.why],
    }));
}

/** How many of the plan's steps remove something, and how many leave something. */
export function uninstallSummary(plan: UninstallStep[]): { removed: number; left: number } {
  return {
    removed: plan.filter((s) => s.act === "remove").length,
    left: plan.filter((s) => s.act === "leave").length,
  };
}

/** A validation check as one line. */
export function checkView(c: Check): { tone: Tone; label: string } {
  const tone: Tone = c.status === "fail" ? "danger" : c.status === "warn" ? "warning" : "success";
  return { tone, label: c.detail ? `${c.check}: ${c.detail}` : c.check };
}
