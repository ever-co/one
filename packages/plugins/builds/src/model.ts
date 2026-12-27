/**
 * The builds page's pure rules: the task shape, labels and durations. No Solid, no DOM —
 * `node --test` runs `model.test.mjs` against this file as it is (Node strips the annotations).
 */

export type TaskState = "starting" | "running" | "done" | "failed";

/** A task as people see it (`GET /v1/tasks`, `GET /v1/tasks/<id>`). */
export interface Task {
  id: string;
  project_id: string | null;
  purpose: string;
  command: string;
  runner: string;
  state: TaskState | string;
  exit_code: number | null;
  error: string | null;
  /** The end of the output; empty unless the installation keeps log bodies. */
  output_tail: string | null;
  created_at: string;
  ended_at: string | null;
}

/** `table[key]`, own entries only: a server string like "constructor" is not a label. */
function lookup<T>(table: Record<string, T>, key: unknown): T | undefined {
  return typeof key === "string" && Object.hasOwn(table, key) ? table[key] : undefined;
}

const PURPOSE: Record<string, string> = {
  render: "Build",
  plugins: "Plugins",
};

/** `render` is a build, `plugins` a framework plugin change; others read as they are. */
export function purposeLabel(purpose: unknown): string {
  const p = typeof purpose === "string" ? purpose : "";
  const known = lookup(PURPOSE, p);
  if (known) return known;
  if (!p) return "Task";
  const words = p.replace(/[-_]+/g, " ");
  return words.charAt(0).toUpperCase() + words.slice(1);
}

/** Still going: its duration grows. */
export function unfinished(task: { state: unknown; ended_at?: string | null }): boolean {
  return !task.ended_at && (task.state === "starting" || task.state === "running");
}

/** Milliseconds from start to end (or to `now` while unfinished); `null` when unknown. */
export function durationMs(
  task: { state: unknown; created_at: string; ended_at?: string | null },
  now: number,
): number | null {
  const start = Date.parse(task.created_at);
  if (Number.isNaN(start)) return null;
  const end = task.ended_at ? Date.parse(task.ended_at) : unfinished(task) ? now : Number.NaN;
  return Number.isNaN(end) ? null : Math.max(0, end - start);
}

/** `45s`, `3m 05s`, `2h 07m`; `—` when unknown. */
export function formatDuration(ms: number | null): string {
  if (ms === null) return "—";
  const seconds = Math.floor(ms / 1000);
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ${String(seconds % 60).padStart(2, "0")}s`;
  return `${Math.floor(minutes / 60)}h ${String(minutes % 60).padStart(2, "0")}m`;
}

/** The exit code, or `—` while there is none. */
export function exitText(code: unknown): string {
  return typeof code === "number" ? String(code) : "—";
}

/** A project's logs, narrowed to build output. */
export function buildLogsHref(slug: string): string {
  return `/projects/${encodeURIComponent(slug)}/logs?source=build`;
}

// ── image builds (spec 032 / H11) ───────────────────────────────────────────

/** Where a build's source came from: a Git commit, and the branch or tag it was read at. */
export interface BuildSource {
  kind?: string;
  commit?: string | null;
  ref?: unknown;
}

/** An image build (`GET /v1/builds`, `GET /v1/builds/<id>`). Never a credential or a secret. */
export interface Build {
  id: string;
  resource_id: string;
  project_id: string;
  environment_id: string;
  deployment_id: string | null;
  strategy: string;
  source: BuildSource | null;
  reused_from: string | null;
  trust: string;
  executor: string | null;
  builder: string | null;
  platforms: string[];
  status: string;
  /** Process name → the image pushed (`registry/repository@sha256:…`). */
  images: Record<string, string> | null;
  error: string | null;
  log_tail: string | null;
  trigger: string;
  log_lines: number;
  log_dropped: number;
  no_cache: boolean;
  timeout_secs: number;
  signature_ref: string | null;
  sbom_summary: { format?: string; packages?: number; licences?: Record<string, number> } | null;
  created_at: string;
  started_at: string | null;
  ended_at: string | null;
}

/** A page of builds, newest first; `next` asks for the page after (`?before=`). */
export interface BuildPage {
  builds: Build[];
  next: string | null;
}

/** One line of a build's log: `head` (the first lines), `tail`, or the `marker` between. */
export interface LogLine {
  seq: number;
  part: string;
  line: string;
}

/** A read of a build's log after a line (`GET /v1/builds/<id>/logs?after=`). */
export interface LogPage {
  build: string;
  status: string;
  lines: LogLine[];
  /** The last line read, for the next read; `null` when there was nothing new. */
  next: number | null;
  total: number;
  dropped: number;
}

/** The detector's view of a resource's source (`POST /v1/builds/detect`). */
export interface DetectPreview {
  resource: string;
  commit: string;
  strategy: string;
  analysis: {
    kind?: string | null;
    builder?: string | null;
    framework?: string | null;
    port?: number | null;
    plan?: {
      language?: string | null;
      package_manager?: string | null;
      install?: string | null;
      build?: string | null;
      start?: string | null;
    };
  } | null;
  dockerfile: string | null;
  dockerfile_error: string | null;
}

/** The statuses a build ends in. */
export const BUILD_ENDED = ["succeeded", "failed", "canceled", "skipped"];

/** It has ended: nothing about it changes any more. */
export function buildEnded(build: { status: unknown }): boolean {
  return typeof build.status === "string" && BUILD_ENDED.includes(build.status);
}

/** It may still be stopped. */
export function cancellable(build: { status: unknown }): boolean {
  return build.status === "queued" || build.status === "running" || build.status === "pushing";
}

/** Milliseconds it ran (to `now` while it runs); `null` before it started. */
export function buildDurationMs(
  build: { status: unknown; started_at: string | null; ended_at: string | null },
  now: number,
): number | null {
  const start = build.started_at ? Date.parse(build.started_at) : Number.NaN;
  if (Number.isNaN(start)) return null;
  const end = build.ended_at ? Date.parse(build.ended_at) : buildEnded(build) ? Number.NaN : now;
  return Number.isNaN(end) ? null : Math.max(0, end - start);
}

/** The commit's first 7 characters, or `—`. */
export function shortCommit(source: BuildSource | null | undefined): string {
  const commit = source?.commit;
  return typeof commit === "string" && commit ? commit.slice(0, 7) : "—";
}

/** The branch or tag the source was read at (`main`, `tag v1.2`), or `""`. */
export function refText(source: BuildSource | null | undefined): string {
  const ref = source?.ref;
  if (typeof ref === "string") return ref;
  if (ref && typeof ref === "object") {
    const r = ref as { branch?: unknown; tag?: unknown };
    if (typeof r.branch === "string") return r.branch;
    if (typeof r.tag === "string") return `tag ${r.tag}`;
  }
  return "";
}

const STRATEGY: Record<string, string> = {
  dockerfile: "Dockerfile",
  detect: "Detected",
  static: "Static site",
  stack: "Compose stack",
  buildpacks: "Buildpacks",
};

/** How the image is made, in words. */
export function strategyLabel(strategy: unknown): string {
  return lookup(STRATEGY, strategy) ?? (typeof strategy === "string" && strategy ? strategy : "—");
}

const TRIGGER: Record<string, string> = {
  api: "Started by hand",
  deployment: "A deployment",
  stack: "Part of a stack",
};

/** What started it. */
export function triggerLabel(trigger: unknown): string {
  return lookup(TRIGGER, trigger) ?? (typeof trigger === "string" && trigger ? trigger : "—");
}

/** The images it pushed, by process, in name order. */
export function imageList(images: Record<string, string> | null | undefined): [string, string][] {
  if (!images || typeof images !== "object") return [];
  return Object.entries(images)
    .filter((e): e is [string, string] => typeof e[1] === "string")
    .sort((a, b) => a[0].localeCompare(b[0]));
}

/** A build's own page. */
export function buildHref(id: string): string {
  return `/builds/${encodeURIComponent(id)}`;
}

/** The line the next read starts after. */
export function lastSeq(held: LogLine[]): number {
  return held.length > 0 ? (held[held.length - 1]?.seq ?? 0) : 0;
}

/**
 * The log after one more read: the lines not yet held, in order. A read is asked after the last
 * line held, so a repeated or late answer adds nothing twice.
 */
export function appendLog(held: LogLine[], page: Pick<LogPage, "lines">): LogLine[] {
  const last = lastSeq(held);
  const fresh = page.lines.filter((l) => l.seq > last);
  return fresh.length > 0 ? [...held, ...fresh] : held;
}

// ── image registries (spec 032 / H11) ───────────────────────────────────────

/** A registry builds push to (`GET /v1/registry/registries`). Its credential is never shown. */
export interface Registry {
  id: string;
  name: string;
  builtin: boolean;
  provider: string;
  flavour: string;
  endpoint: string;
  namespace: string | null;
  username: string | null;
  has_credential: boolean;
  has_ca_bundle: boolean;
  default_push: boolean;
  allow_delete: boolean;
  created_at: string;
}

/** The workspace's registries and the provider kinds this installation has. */
export interface RegistryList {
  registries: Registry[];
  providers: string[];
}

/** What a connection test said (`POST /v1/registry/registries/<id>/test`). */
export interface RegistryTest {
  registry: string;
  ok: boolean;
  reason?: string;
  detail?: string;
}

/** A page of a repository's tags (`GET /v1/registry/registries/<id>/tags`). */
export interface TagPage {
  registry: string;
  repository: string;
  tags: string[];
  next: string | null;
}

/** The registry kinds the add form offers (not One's own), with a usual host when there is one. */
export const FLAVOURS: { value: string; label: string; endpoint: string }[] = [
  { value: "ghcr", label: "GitHub Container Registry", endpoint: "ghcr.io" },
  { value: "dockerhub", label: "Docker Hub", endpoint: "registry-1.docker.io" },
  { value: "gitlab", label: "GitLab", endpoint: "registry.gitlab.com" },
  { value: "ecr", label: "Amazon ECR", endpoint: "" },
  { value: "gar", label: "Google Artifact Registry", endpoint: "" },
  { value: "acr", label: "Azure Container Registry", endpoint: "" },
  { value: "quay", label: "Quay", endpoint: "quay.io" },
  { value: "harbor", label: "Harbor", endpoint: "" },
  { value: "generic", label: "Another OCI registry", endpoint: "" },
];

/** A flavour in words (`Built in` for One's own). */
export function flavourLabel(flavour: unknown): string {
  if (flavour === "builtin") return "Built in";
  const known = FLAVOURS.find((f) => f.value === flavour);
  if (known) return known.label;
  return typeof flavour === "string" && flavour ? flavour : "—";
}

const TEST_REASON: Record<string, string> = {
  credential_refused: "The registry refused the credential.",
  unreachable: "One could not reach the registry.",
  provider: "The registry's settings are not usable.",
  failed: "The registry answered with an error.",
};

/** A test's outcome in a sentence, and its detail when there is one. */
export function testText(test: RegistryTest): { ok: boolean; title: string; detail?: string } {
  if (test.ok) return { ok: true, title: "One reached the registry with its credential." };
  const title = lookup(TEST_REASON, test.reason) ?? "The test failed.";
  return test.detail ? { ok: false, title, detail: test.detail } : { ok: false, title };
}

/** Where a registry's repositories live: `endpoint/namespace/`. */
export function registryPrefix(registry: Pick<Registry, "endpoint" | "namespace">): string {
  return registry.namespace
    ? `${registry.endpoint}/${registry.namespace}/`
    : `${registry.endpoint}/`;
}

/** Why a repository name is not one the tags read accepts (`team/app`), or `null`. */
export function repositoryProblem(repository: string): string | null {
  const r = repository.trim();
  if (!r) return "Name a repository.";
  if (r.length > 255) return "At most 255 characters.";
  return /^[a-z0-9]+([._/-][a-z0-9]+)*$/.test(r)
    ? null
    : "Lower-case letters and digits, with . _ - / between them.";
}
