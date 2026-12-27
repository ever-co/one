// Pure rules of the sources pages (spec 029 / H08), tested with `node --test`. No imports.

/** A connection as `GET /v1/sources/connections` lists it (credentials are never returned). */
export interface Connection {
  id: string;
  host: string;
  kind: "installation" | "token" | "basic" | "ssh_key" | "oauth_app" | "none" | string;
  label: string;
  external_ref: string | null;
  login: string | null;
  base_url: string | null;
  internal_url: string | null;
  host_key_fingerprint: string | null;
  /** An `ssh_key` connection's public key: add it to the server (never a secret). */
  public_key?: string | null;
  /** The workspace's own App an installation belongs to (`happ_…`). */
  app_id?: string | null;
  status: "ok" | "needs_reconnect" | "host_key_changed" | "revoked" | string;
  created_by: string;
  created_at: string;
}

/** A workspace's own Git host App as `GET /v1/sources/apps` lists it (never a secret). */
export interface HostApp {
  id: string;
  host: string;
  status: "pending" | "ready" | string;
  web_base: string;
  api_base: string;
  organization: string | null;
  external_id: string | null;
  slug: string | null;
  name: string;
  owner: string | null;
  html_url: string | null;
  client_id: string | null;
  created_by: string;
  created_at: string;
  install_url?: string;
}

/** What `POST /v1/sources/apps` answers: the form a browser posts to the host. */
export interface AppForm {
  app: string;
  name: string;
  post_url: string;
  manifest: string;
  expires_in: number;
}

/** A repository a connection can read. */
export interface SourceRepo {
  owner: string;
  name: string;
  external_id: string | null;
  default_branch: string;
  private: boolean;
  html_url: string | null;
}

/** A branch or a tag and its commit. */
export interface RefInfo {
  name: string;
  sha: string;
}

/** What `GET /v1/sources/resources/{id}` says about a resource's Git source. */
export interface Binding {
  resource_id: string;
  connection: { id: string; host: string; label: string; status: string };
  repo: string;
  ref: { branch?: string; tag?: string; commit?: string };
  root_dir: string | null;
  watch_paths: string[] | null;
  skip_markers: boolean;
  auto: string;
  last_seen_commit: string | null;
  last_event_at: string | null;
  head: string | null;
  health: "ok" | "webhook_failing" | "unavailable" | "paused" | string;
  health_reason: string | null;
  delivery: string | null;
  delivery_reason: string | null;
  next_poll_at: string | null;
  webhook: {
    state: string;
    reason: string | null;
    failed_deliveries: number;
    last_delivery_at: string | null;
  } | null;
  clone: { narrowed: boolean; credential: string | null; warning: string | null };
}

/** The Git hosts a connection can name, as people know them. */
export const HOSTS = [
  { id: "github", label: "GitHub", kinds: ["installation", "token", "none"], selfManaged: false },
  { id: "gitlab", label: "GitLab", kinds: ["token", "none"], selfManaged: true },
  {
    id: "bitbucket",
    label: "Bitbucket Cloud",
    kinds: ["token", "basic", "none"],
    selfManaged: false,
  },
  {
    id: "gitea",
    label: "Gitea, Forgejo or Codeberg",
    kinds: ["token", "oauth_app", "none"],
    selfManaged: true,
  },
  {
    id: "git",
    label: "Any Git server",
    kinds: ["basic", "token", "ssh_key", "none"],
    selfManaged: true,
  },
] as const;

/** How a connection proves it may read: in words. */
export const KIND_WORDS: Record<string, string> = {
  installation: "App installation",
  token: "Access token",
  basic: "User and password",
  ssh_key: "SSH key made by Ever One",
  oauth_app: "Your OAuth application",
  none: "Public repositories only",
};

export function hostLabel(host: string): string {
  return HOSTS.find((h) => h.id === host)?.label ?? host;
}

type Tone = "neutral" | "info" | "progress" | "success" | "warning" | "danger";

/** A connection's status as a chip. */
export function connectionStatus(status: string): { tone: Tone; label: string } {
  switch (status) {
    case "ok":
      return { tone: "success", label: "Connected" };
    case "needs_reconnect":
      return { tone: "danger", label: "Needs reconnecting" };
    case "authorize":
      return { tone: "warning", label: "Waiting for authorization" };
    case "host_key_changed":
      return { tone: "danger", label: "Host key changed" };
    case "revoked":
      return { tone: "neutral", label: "Revoked" };
    default:
      return { tone: "neutral", label: status };
  }
}

/** A connection's status, read with its kind: an OAuth application nobody authorized yet waits. */
export function connectionState(c: { kind: string; status: string }): string {
  return c.kind === "oauth_app" && c.status === "needs_reconnect" ? "authorize" : c.status;
}

/** A binding's health as a chip. */
export function bindingHealth(health: string): { tone: Tone; label: string } {
  switch (health) {
    case "ok":
      return { tone: "success", label: "Healthy" };
    case "webhook_failing":
      return { tone: "warning", label: "Webhook failing" };
    case "unavailable":
      return { tone: "danger", label: "Repository unavailable" };
    case "paused":
      return { tone: "neutral", label: "Paused" };
    default:
      return { tone: "neutral", label: health };
  }
}

/** How new commits are learnt of, in words. */
export function deliveryWords(delivery: string | null): string {
  switch (delivery) {
    case "app":
      return "The host's app tells Ever One";
    case "webhook":
      return "A webhook on the repository";
    case "poll":
      return "Polling";
    case "pending":
      return "Being set up";
    case null:
    case "":
      return "Not set up yet";
    default:
      return delivery;
  }
}

/** A ref as a person reads it: `branch main`, `tag v1.2`, `commit 1a2b3c4`. */
export function refWords(ref: { branch?: string; tag?: string; commit?: string }): string {
  if (ref.branch) return `branch ${ref.branch}`;
  if (ref.tag) return `tag ${ref.tag}`;
  if (ref.commit) return `commit ${ref.commit.slice(0, 7)}`;
  return "no ref";
}

/** A commit as people compare it. */
export function shortSha(sha: string | null | undefined): string {
  return sha ? sha.slice(0, 7) : "—";
}

/** An SSH server's address as a connection names it: `ssh://user@host[:port]` or `user@host:path`. */
export function isSshAddress(address: string): boolean {
  return (
    /^ssh:\/\/[^\s@/]+@[^\s/]+(\/\S*)?$/.test(address) || /^[^\s@/:]+@[^\s:/]+:\S*$/.test(address)
  );
}

/** What a connect form sends, or the first problem with it. */
export function connectInput(form: {
  host: string;
  kind: string;
  label: string;
  installation?: string;
  app?: string;
  token?: string;
  user?: string;
  password?: string;
  base_url?: string;
  host_key?: string;
  client_id?: string;
  client_secret?: string;
}): { input: Record<string, string>; problem?: undefined } | { problem: string } {
  const input: Record<string, string> = { host: form.host, kind: form.kind };
  const label = form.label.trim();
  if (label) input.label = label;
  const base = (form.base_url ?? "").trim();
  if (form.kind === "ssh_key") {
    if (!isSshAddress(base)) {
      return {
        problem:
          "The server's SSH address is ssh://git@git.example.com:2222 or git@git.example.com.",
      };
    }
    input.base_url = base.replace(/\/+$/, "");
  } else if (base) {
    if (!/^https:\/\/[^\s/]+/.test(base)) {
      return { problem: "The address starts with https://, such as https://git.example.com." };
    }
    input.base_url = base.replace(/\/+$/, "");
  } else if (form.host === "git") {
    return { problem: "Any Git server needs its address, such as https://git.example.com." };
  }
  const hostKey = (form.host_key ?? "").trim();
  if (hostKey) {
    if (
      !/^(SHA256:\S+|(ssh-ed25519|ecdsa-sha2-nistp(256|384|521)) [A-Za-z0-9+/=]+)/.test(hostKey)
    ) {
      return {
        problem:
          "The host key is its SHA256:… fingerprint, or its line as in known_hosts (ssh-ed25519 AAAA…).",
      };
    }
    input.host_key = hostKey;
  }
  switch (form.kind) {
    case "installation": {
      const id = (form.installation ?? "").trim();
      if (!id) return { problem: "The app installation's id is needed." };
      input.installation = id;
      const app = (form.app ?? "").trim();
      if (app) input.app = app;
      break;
    }
    case "ssh_key":
      break;
    case "oauth_app": {
      const id = (form.client_id ?? "").trim();
      const secret = (form.client_secret ?? "").trim();
      if (!id || !secret) return { problem: "The application's client id and secret are needed." };
      input.client_id = id;
      input.client_secret = secret;
      break;
    }
    case "token": {
      const token = (form.token ?? "").trim();
      if (!token) return { problem: "Paste the access token." };
      input.token = token;
      break;
    }
    case "basic": {
      const user = (form.user ?? "").trim();
      if (!user || !form.password) return { problem: "A user and a password are needed." };
      input.user = user;
      input.password = form.password;
      break;
    }
    case "none":
      break;
    default:
      return { problem: "Choose how Ever One proves it may read." };
  }
  return { input };
}

/** What an App registration form sends, or the first problem with it. */
export function appInput(form: {
  host: string;
  name?: string;
  organization?: string;
  web_base?: string;
}): { input: Record<string, string>; problem?: undefined } | { problem: string } {
  const input: Record<string, string> = { host: form.host };
  const name = (form.name ?? "").trim();
  if (name) {
    if (name.length > 34) return { problem: "GitHub takes App names of at most 34 characters." };
    input.name = name;
  }
  const org = (form.organization ?? "").trim();
  if (org) {
    if (!/^[A-Za-z0-9-]{1,39}$/.test(org)) {
      return { problem: "The organization is its login: letters, digits and hyphens." };
    }
    input.organization = org;
  }
  const web = (form.web_base ?? "").trim();
  if (web) {
    if (!/^https:\/\/[^\s/]+/.test(web)) {
      return { problem: "A GitHub Enterprise Server's address starts with https://." };
    }
    input.web_base = web.replace(/\/+$/, "");
  }
  return { input };
}

/** The source block a resource's spec gets for a repository and a branch (spec 029 `sourceGit`). */
export function gitSource(choice: {
  connection: string;
  repo: string;
  branch: string;
  root_dir?: string;
}): Record<string, unknown> {
  const source: Record<string, unknown> = {
    kind: "git",
    connection: choice.connection,
    repo: choice.repo,
    ref: { branch: choice.branch },
  };
  const root = (choice.root_dir ?? "").trim().replace(/^\/+|\/+$/g, "");
  if (root) source.root_dir = root;
  return source;
}

/** An entry of `GET /v1/sources/connections/{id}/tree` (a recursive listing under a path). */
export interface TreeEntry {
  path: string;
  kind: "file" | "dir" | "symlink" | "submodule" | string;
  size: number | null;
}

/** The parent of a directory (`""` is the repository's root). */
export function parentDir(dir: string): string {
  const at = dir.lastIndexOf("/");
  return at < 0 ? "" : dir.slice(0, at);
}

/** The directories directly under `dir` in a recursive listing, sorted by name. */
export function childDirs(entries: TreeEntry[], dir: string): string[] {
  const prefix = dir ? `${dir}/` : "";
  const names = new Set<string>();
  for (const e of entries) {
    if (!e.path.startsWith(prefix)) continue;
    const rest = e.path.slice(prefix.length);
    const slash = rest.indexOf("/");
    if (slash > 0) names.add(rest.slice(0, slash));
    else if (e.kind === "dir" && rest) names.add(rest);
  }
  return [...names].sort((a, b) => a.localeCompare(b)).map((n) => prefix + n);
}

/** The files a build reads first, as a hint of where an app lives. */
const BUILD_FILES = [
  "Dockerfile",
  "compose.yaml",
  "compose.yml",
  "docker-compose.yml",
  "docker-compose.yaml",
  "package.json",
  "Cargo.toml",
  "go.mod",
  "pyproject.toml",
  "requirements.txt",
  "Gemfile",
  "pom.xml",
  "build.gradle",
  "composer.json",
  "index.html",
];

/** The build files directly in `dir`, in the order a build reads them. */
export function buildHints(entries: TreeEntry[], dir: string): string[] {
  const prefix = dir ? `${dir}/` : "";
  const here = new Set(
    entries
      .filter((e) => e.kind === "file" && e.path.startsWith(prefix))
      .map((e) => e.path.slice(prefix.length))
      .filter((rest) => !rest.includes("/")),
  );
  return BUILD_FILES.filter((f) => here.has(f));
}

/** An archive the platform takes directly (`POST`); larger ones are declared first. */
export const UPLOAD_DIRECT_MAX = 100 * 1024 * 1024;
/** The largest archive the platform takes. */
export const UPLOAD_MAX = 500 * 1024 * 1024;
const ARCHIVES = [".zip", ".tar", ".tar.gz", ".tgz", ".tar.zst", ".tzst"];

/** Why a file cannot be uploaded as a source, or nothing. */
export function archiveProblem(name: string, size: number): string | undefined {
  const lower = name.toLowerCase();
  if (!ARCHIVES.some((ext) => lower.endsWith(ext))) {
    return "Upload a .zip, .tar, .tar.gz or .tar.zst archive of the folder.";
  }
  if (size === 0) return "The archive is empty.";
  if (size > UPLOAD_MAX) return "The archive is over 500 MiB.";
  return undefined;
}

/** What an image form sets as the resource's `source`, or the first problem with it. */
export function imageSource(form: {
  repository: string;
  pin: "tag" | "digest" | "track";
  value: string;
  track_mode?: "tag" | "semver" | "regex";
  registry?: string;
}): { source: Record<string, unknown>; problem?: undefined } | { problem: string } {
  const repository = form.repository.trim().toLowerCase();
  if (!/^[a-z0-9][a-z0-9.:-]*(\/[a-z0-9._-]+)*$/.test(repository)) {
    return { problem: "The image is a repository such as ghcr.io/acme/web or nginx." };
  }
  const value = form.value.trim();
  const source: Record<string, unknown> = { kind: "image", repository };
  const registry = (form.registry ?? "").trim();
  if (registry) source.registry = registry;
  switch (form.pin) {
    case "tag":
      if (!/^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$/.test(value)) {
        return { problem: "A tag is letters, digits, dots, dashes or underscores, such as 1.4." };
      }
      source.tag = value;
      break;
    case "digest":
      if (!/^sha256:[0-9a-f]{64}$/.test(value)) {
        return { problem: "A digest is sha256: followed by 64 hexadecimal digits." };
      }
      source.digest = value;
      break;
    case "track":
      if (!value) return { problem: "Say which tags to follow, such as ^1.4 or latest." };
      source.track = { mode: form.track_mode ?? "semver", value };
      break;
  }
  return { source };
}

/** What `builds.detect` (spec 032 / H11) answers for a resource's source. */
export type Detected = {
  resource: string;
  commit: string;
  strategy?: string;
  analysis: {
    kind?: string | null;
    builder?: string | null;
    framework?: string | null;
    root?: string | null;
    monorepo?: boolean;
    port?: number | null;
    plan: {
      language?: string;
      framework?: string;
      package_manager?: string;
      versions?: Record<string, string>;
      install?: string;
      build?: string;
      start?: string;
      port?: number;
      static_output?: string;
    };
    variables: { name: string; required: boolean; secret_like: boolean; provided_by?: string }[];
    wants: { kind: string; engine: string }[];
    findings: {
      code: string;
      level: "blocker" | "warning" | "info";
      subject: string;
      fix: string;
    }[];
  };
  dockerfile?: string | null;
  dockerfile_error?: string | null;
};

/** The scan's facts, in the order a person reads them; a fact the detector left out is skipped. */
export function detectedFacts(d: Detected): { term: string; value: string }[] {
  const a = d.analysis;
  const p = a.plan;
  const versions = Object.entries(p.versions ?? {})
    .map(([k, v]) => `${k} ${v}`)
    .join(", ");
  const facts: [string, string | number | null | undefined][] = [
    ["Commit", shortSha(d.commit)],
    ["Directory", a.root === "" ? "the repository's root" : a.root],
    ["Language", [p.language, versions && `(${versions})`].filter(Boolean).join(" ")],
    ["Framework", a.framework ?? p.framework],
    ["Package manager", p.package_manager],
    ["Built with", builtWith(d)],
    ["Install", p.install],
    ["Build", p.build],
    ["Start", p.start],
    ["Static output", p.static_output],
    ["Listens on port", a.port ?? p.port],
    ["Wants attached", a.wants.map((w) => `${w.engine} (${w.kind})`).join(", ")],
    [
      "Variables it needs",
      a.variables
        .filter((v) => v.required && !v.provided_by)
        .map((v) => v.name)
        .join(", "),
    ],
  ];
  return facts
    .filter(([, v]) => v !== undefined && v !== null && v !== "")
    .map(([term, v]) => ({ term, value: String(v) }));
}

/**
 * What the build of this scan builds with, in words. Beside the repository's own Dockerfile the
 * analysis's builder stays that Dockerfile, but the `detect` and `static` strategies pass over it
 * and build from the resource's settings, as the scan's warning says.
 */
function builtWith(d: Detected): string | undefined {
  if (d.analysis.builder === "dockerfile") {
    if (d.strategy === "detect") {
      return "a Dockerfile written from the resource's commands, not the repository's own";
    }
    if (d.strategy === "static") {
      return "the static server, from the resource's commands and output directory, not the repository's own Dockerfile";
    }
  }
  return builderWords(d.analysis.builder);
}

/** How the detector would build it, in words. */
export function builderWords(builder?: string | null): string | undefined {
  switch (builder) {
    case "detect":
      return "a Dockerfile written from what the repository is";
    case "dockerfile":
      return "the repository's own Dockerfile";
    case "static":
      return "its files, served as they are";
    case "stack":
      return "each service of its stack file";
    case "image":
      return "nothing (an image someone else built)";
    default:
      return undefined;
  }
}

/** A finding's tone. */
export function findingTone(level: string): "danger" | "warning" | "neutral" {
  return level === "blocker" ? "danger" : level === "warning" ? "warning" : "neutral";
}

/** Findings in the order a person deals with them: blockers, then warnings, then the rest. */
export function byUrgency<T extends { level: string }>(findings: T[]): T[] {
  const rank = (level: string) => (level === "blocker" ? 0 : level === "warning" ? 1 : 2);
  return [...findings].sort((a, b) => rank(a.level) - rank(b.level));
}
