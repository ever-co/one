import {
  A,
  classifyProblem,
  createFeed,
  me,
  problemMessage,
  refusalCode,
  useNavigate,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  buttonVariants,
  type Column,
  copyText,
  DataTable,
  DensityToggle,
  Dialog,
  EmptyState,
  FilterChips,
  formatDateTime,
  Loading,
  LoadMore,
  type MenuItem,
  NativeSelect,
  ProblemState,
  parseSort,
  StatusChip,
  type StatusTone,
  sortParam,
  toast,
} from "@ever-one/ui";
import ExternalLink from "lucide-solid/icons/external-link";
import Rocket from "lucide-solid/icons/rocket";
import { createSignal, For, type JSX, Show } from "solid-js";

// ── API shapes ──────────────────────────────────────────────────────────────

export type Status =
  | "queued"
  | "building"
  | "releasing"
  | "deploying"
  | "waiting_approval"
  | "ready"
  | "error"
  | "rejected"
  | "rolled_back"
  | "canceled"
  | "superseded"
  | "skipped"
  | "unknown";

/** One step a resource's pipeline went through, with when it began (spec 031). */
export interface Phase {
  label: string;
  at: string;
}

type Provisioning =
  | { status: "provisioned"; url: string }
  | { status: "pending"; reason: string }
  // A rollout publishes no URL of its own: its resource's routes carry the addresses.
  | { status: "not-applicable" };

export interface Deployment {
  id: string;
  projectId: string;
  /** The project's slug; on list and create responses only. */
  project?: string;
  env: string;
  /** The preview ref it serves (`branch:feature/x`, `pr:42`, …), for a per-ref preview. */
  ref?: string;
  target: string;
  gitRef: string | null;
  commit: string | null;
  renderId: string | null;
  status: Status;
  url?: string;
  provisioning: Provisioning;
  source: string;
  createdAt: string;
  readyAt: string | null;
  /** The resource this row is a rollout of (spec 024); a site's build has none. */
  resourceId?: string;
  /** The release it rolls out (or, for a site, the release of its render). */
  releaseId?: string;
  /** Why a rollout failed. */
  message?: string;
  /** What started a resource's pipeline: `manual`, `push`, `hook`, `image`, `promote`, … */
  trigger?: string;
  /** What the trigger said (commit, message head, author, ref, digest, hook). */
  triggerDetail?: Record<string, unknown>;
  /** The build that made its images. */
  buildId?: string;
  /** The durable program carrying it out (`prg_…`). */
  programId?: string;
  /** The steps it went through, in order. */
  phases?: Phase[];
  /** What a person should know: its snapshots, a `post` command that failed with `continue`. */
  notes?: string[];
}

/** A resource's pipeline is still working while its row is in one of these. */
export const WORKING: readonly string[] = [
  "queued",
  "building",
  "releasing",
  "deploying",
  "waiting_approval",
];

/** What started a pipeline, as people say it. */
export function triggerLabel(trigger: string | undefined): string {
  switch (trigger) {
    case undefined:
      return "—";
    case "push":
      return "A push";
    case "tag":
      return "A tag";
    case "manual":
      return "By hand";
    case "api":
      return "The API";
    case "hook":
      return "A deploy hook";
    case "image":
      return "A new image";
    case "config":
      return "A configuration change";
    case "promote":
      return "A promotion";
    case "rollback":
      return "A rollback";
    case "auto-rollback":
      return "An automatic rollback";
    case "restart":
      return "A restart";
    case "preview":
      return "A preview";
    case "tenant":
      return "A tenant's change";
    default:
      return trigger;
  }
}

/** A release's id as people compare it: `rel_` and its last 8 characters. */
export const shortRelease = (id: string | null | undefined) =>
  id ? (id.length > 16 ? `rel_…${id.slice(-8)}` : id) : "—";

/** A resource's deployments, newest first (spec 031 decision 26). */
export const resourceDeploymentsUrl = (resource: string) =>
  `/v1/deployments/resources/${encodeURIComponent(resource)}`;

export interface Pointer {
  env: string;
  /** Set for a per-ref preview (`<project>-<ref>.<zone>`, spec 001 D17). */
  ref?: string;
  current: Deployment | null;
  latest: Deployment | null;
  rolledBack: boolean;
}

// ── helpers ─────────────────────────────────────────────────────────────────

export const ENVIRONMENTS = ["production", "preview", "development"];

/** A preview ref key as people say it: `feature/x`, `tag v1.2`, `PR #42`, a short commit. */
export function refLabel(key: string): string {
  const [kind, ...rest] = key.split(":");
  const name = rest.join(":");
  switch (kind) {
    case "branch":
      return name;
    case "tag":
      return `tag ${name}`;
    case "pr":
      return `PR #${name}`;
    case "commit":
      return name.slice(0, 8);
    default:
      return key;
  }
}

export const topics = () => (me() ? [`deployments:${me()?.workspace.id}`] : []);

/** A deployment's status in the console's one status vocabulary. */
export function StatusBadge(props: { status: string }) {
  return <StatusChip domain="deployment" state={props.status} />;
}

/** Why a deployment has no URL yet. */
const PENDING: Record<string, { label: string; tone: StatusTone }> = {
  "publish-not-run": { label: "URL not published yet", tone: "neutral" },
  "publish-failed": { label: "Publishing the URL failed", tone: "danger" },
  "upload-not-run": { label: "Not uploaded yet", tone: "neutral" },
  "upload-failed": { label: "Upload failed", tone: "danger" },
};

function urlOf(d: Deployment): string | undefined {
  return d.url ?? (d.provisioning?.status === "provisioned" ? d.provisioning.url : undefined);
}

function host(url: string): string {
  try {
    return new URL(url).host;
  } catch {
    return url;
  }
}

/** The URL when there is one, and whether it is provisioned yet; separate from the status. */
export function UrlState(props: { deployment: Deployment }) {
  const pending = () =>
    props.deployment.provisioning?.status === "pending" ? props.deployment.provisioning : null;
  return (
    <span class="inline-flex flex-wrap items-center gap-2">
      <Show when={urlOf(props.deployment)}>
        {(url) => (
          <a
            href={url()}
            target="_blank"
            rel="noreferrer"
            class="inline-flex items-center gap-1 text-primary hover:underline"
            onClick={(e) => e.stopPropagation()}
          >
            {host(url())}
            <ExternalLink class="h-3 w-3" />
          </a>
        )}
      </Show>
      <Show when={pending()}>
        {(p) => {
          const view = () => PENDING[p().reason] ?? { label: p().reason, tone: "neutral" as const };
          return <StatusChip tone={view().tone} label={view().label} />;
        }}
      </Show>
      <Show when={!urlOf(props.deployment) && !pending()}>
        {/* A rollout publishes no URL of its own: its resource's routes carry the addresses. */}
        <Show
          when={props.deployment.resourceId}
          fallback={<span class="text-muted-foreground">—</span>}
        >
          <Badge>Rollout</Badge>
        </Show>
      </Show>
    </span>
  );
}

export const shortSha = (sha: string | null | undefined) => (sha ? sha.slice(0, 7) : "—");

function query(params: Record<string, string | null | undefined>): string {
  const q = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) if (value) q.set(key, value);
  return q.toString();
}

export const listHref = (slug: string) => `/projects/${encodeURIComponent(slug)}/deployments`;
export const detailHref = (slug: string, id: string) =>
  `${listHref(slug)}/${encodeURIComponent(id)}`;

export const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

export function failed(label: string, error: unknown) {
  const title =
    refusalCode(error) === "unsupported"
      ? "This target can't re-point without a rebuild"
      : classifyProblem(error) === "not-configured"
        ? "No deploy target is configured"
        : label;
  toast(title, { description: problemMessage(error), tone: "danger" });
}

export interface Confirmation {
  title: string;
  description: string;
  action: string;
  destructive?: boolean;
  run: () => Promise<unknown>;
  done: string;
  failure: string;
}

/** Promote, roll back and cancel all ask first. */
export function ConfirmDialog(props: {
  confirmation: Confirmation | null;
  onClose: () => void;
  onDone?: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const run = async () => {
    const c = props.confirmation;
    if (!c) return;
    setBusy(true);
    try {
      await c.run();
      toast(c.done, { tone: "success" });
      props.onClose();
      props.onDone?.();
    } catch (error) {
      failed(c.failure, error);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.confirmation !== null}
      onOpenChange={(open) => !open && props.onClose()}
      title={props.confirmation?.title ?? ""}
      description={props.confirmation?.description}
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Cancel
          </Button>
          <Button
            variant={props.confirmation?.destructive ? "destructive" : "default"}
            loading={busy()}
            onClick={() => void run()}
          >
            {props.confirmation?.action}
          </Button>
        </>
      }
    />
  );
}

export function EnvironmentFilter(props: { value: string; onChange: (env: string) => void }) {
  return (
    <NativeSelect
      aria-label="Environment"
      class="w-48"
      value={props.value}
      onChange={(e) => props.onChange(e.currentTarget.value)}
    >
      <option value="">All environments</option>
      <For each={ENVIRONMENTS}>{(env) => <option value={env}>{env}</option>}</For>
      <Show when={props.value && !ENVIRONMENTS.includes(props.value)}>
        <option value={props.value}>{props.value}</option>
      </Show>
    </NativeSelect>
  );
}

// ── lists ───────────────────────────────────────────────────────────────────

export function DeploymentList(props: {
  project?: string;
  env: string;
  /** The first step an empty list offers (a project's page passes its Deploy button). */
  emptyAction?: JSX.Element;
}) {
  const navigate = useNavigate();
  const [search, setSearch] = useSearchParams();
  const sort = () => parseSort(typeof search.sort === "string" ? search.sort : null);
  const feed = createFeed<Deployment>({
    url: (cursor) =>
      `/v1/deployments?${query({ project: props.project, env: props.env, limit: "25", cursor })}`,
    key: (d) => d.id,
    topics,
  });
  const slugOf = (d: Deployment) => d.project ?? props.project;
  const open = (d: Deployment) => {
    const slug = slugOf(d);
    if (slug) navigate(detailHref(slug, d.id));
  };
  // The row opens its deployment on a click anywhere; this link in its first cell does the same
  // from the keyboard (and names the deploy for screen readers). `data-row-opener` marks it as the
  // row's opener for the keyboard-only check (spec 007).
  const opener = (d: Deployment, text: string) => {
    const slug = slugOf(d);
    if (!slug) return text;
    return (
      <A
        href={detailHref(slug, d.id)}
        data-row-opener
        class="font-medium hover:text-primary hover:underline"
        onClick={(e) => e.stopPropagation()}
      >
        {text}
        <span class="sr-only">, deploy of {shortSha(d.commit)}</span>
      </A>
    );
  };
  const menu = (d: Deployment): MenuItem[] => {
    const items: MenuItem[] = [];
    const slug = slugOf(d);
    if (slug) items.push({ label: "Open", onSelect: () => navigate(detailHref(slug, d.id)) });
    const commit = d.commit;
    if (commit) {
      items.push({
        label: "Copy the commit",
        onSelect: () => {
          void copyText(commit).then((ok) =>
            ok
              ? toast("Copied", { description: commit })
              : toast("Could not copy", { description: commit, tone: "danger" }),
          );
        },
      });
    }
    if (!props.env) {
      items.push({ label: `Only ${d.env}`, onSelect: () => setSearch({ env: d.env }) });
    }
    return items;
  };
  const columns = (): Column<Deployment>[] => [
    ...(props.project
      ? []
      : [
          {
            id: "project",
            header: "Project",
            card: "title" as const,
            class: "font-medium",
            sortBy: (d: Deployment) => d.project ?? d.projectId,
            cell: (d: Deployment) => opener(d, d.project ?? d.projectId),
          },
        ]),
    {
      id: "env",
      header: "Environment",
      card: props.project ? "title" : "field",
      sortBy: (d) => d.env,
      cell: (d) => (props.project ? opener(d, d.env) : d.env),
    },
    {
      id: "status",
      header: "Status",
      sortBy: (d) => d.status,
      cell: (d) => <StatusBadge status={d.status} />,
    },
    { id: "url", header: "URL", cell: (d) => <UrlState deployment={d} /> },
    {
      id: "commit",
      header: "Commit",
      cell: (d) => (
        <>
          <code class="text-xs">{shortSha(d.commit)}</code>
          <Show when={d.gitRef}>
            <span class="ml-2 text-muted-foreground">{d.gitRef}</span>
          </Show>
        </>
      ),
    },
    {
      id: "source",
      header: "Source",
      class: "text-muted-foreground",
      sortBy: (d) => d.source,
      cell: (d) => d.source,
    },
    {
      id: "created",
      header: "Created",
      align: "right",
      class: "text-muted-foreground",
      sortBy: (d) => Date.parse(d.createdAt),
      sortFirst: "desc",
      cell: (d) => formatDateTime(d.createdAt),
    },
  ];
  return (
    <Show
      when={!feed.error()}
      fallback={
        <ProblemState
          error={feed.error()}
          subject="deployments"
          onRetry={feed.retry}
          notFound={props.project ? PROJECT_NOT_FOUND : undefined}
        />
      }
    >
      <Show when={feed.ready()} fallback={<Loading />}>
        <Show
          when={feed.items().length > 0}
          fallback={
            <EmptyState
              icon={<Rocket class="h-5 w-5" />}
              title={props.env ? `No ${props.env} deployments` : "No deployments yet"}
              description={
                props.project
                  ? "Deploy this project and every run shows up here with its status."
                  : "Deploys from the console, the CLI or the API show up here as they happen."
              }
              action={
                props.emptyAction ?? (
                  <Show when={!props.project}>
                    <A href="/" class={buttonVariants()}>
                      Open projects
                    </A>
                  </Show>
                )
              }
              docs={{ page: "platform/deployments" }}
            />
          }
        >
          <div class="mb-3 flex flex-wrap items-center justify-between gap-2">
            <FilterChips
              chips={props.env ? [{ id: "env", label: `Environment: ${props.env}` }] : []}
              onRemove={() => setSearch({ env: undefined })}
            />
            <DensityToggle class="ml-auto" />
          </div>
          <DataTable
            rows={feed.items()}
            columns={columns()}
            caption={
              props.env ? `${props.env} deployments, newest first` : "Deployments, newest first"
            }
            sort={sort()}
            onSortChange={(next) => setSearch({ sort: sortParam(next) })}
            onRowClick={open}
            rowName={(d) => `${d.env} ${shortSha(d.commit)}`}
            rowMenu={menu}
            partial={feed.hasMore()}
          />
          <LoadMore feed={feed} />
        </Show>
      </Show>
    </Show>
  );
}
