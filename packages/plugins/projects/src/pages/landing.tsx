import { A, api, can, me, useLiveQuery, useNavigate } from "@ever-one/plugin-sdk";
import { Alert, Badge, Button, EmptyState, PageHeader, Spinner } from "@ever-one/ui";
import Boxes from "lucide-solid/icons/boxes";
import FolderGit2 from "lucide-solid/icons/folder-git-2";
import GitBranch from "lucide-solid/icons/git-branch";
import LayoutGrid from "lucide-solid/icons/layout-grid";
import Plus from "lucide-solid/icons/plus";
import { createResource, For, Show } from "solid-js";
import {
  connectHref,
  type Host,
  isAppProject,
  type Listing,
  type Project,
  StatusBadge,
  topics,
} from "../shared";

/**
 * First run (R20): someone who signed in without a Git host connects one before anything else,
 * since every project and the registry live in Git. A grant the host no longer honours asks for
 * a reconnect.
 */
function GitHostPrompt(props: { hosts: Host[] }) {
  const linkable = () => props.hosts.filter((h) => h.connect_url);
  const stale = () => props.hosts.filter((h) => h.reconnect && h.connect_url);
  const none = () => linkable().length > 0 && !props.hosts.some((h) => h.connected);
  return (
    <>
      <Show when={stale().length > 0}>
        <Alert tone="danger" class="mb-6" title="Reconnect your Git host">
          Your access to{" "}
          {stale()
            .map((h) => h.label)
            .join(" and ")}{" "}
          no longer works, so projects there cannot be read or pushed as you.{" "}
          <For each={stale()}>
            {(h) => (
              <a
                href={connectHref(h, "/") ?? "#"}
                rel="external"
                class="mr-3 font-medium underline"
              >
                Reconnect {h.label}
              </a>
            )}
          </For>
        </Alert>
      </Show>
      <Show when={none() && stale().length === 0}>
        <Alert class="mb-6" title="Connect a Git host for Ever Zero sites">
          Ever Zero sites and your team's registry live in Git, read and written as you. App
          projects do not need one.{" "}
          <For each={linkable()}>
            {(h) => (
              <a
                href={connectHref(h, "/") ?? "#"}
                rel="external"
                class="mr-3 font-medium text-primary underline"
              >
                Connect {h.label}
              </a>
            )}
          </For>
        </Alert>
      </Show>
    </>
  );
}

// ── / (projects-first landing) ──────────────────────────────────────────────

function ProjectCard(props: { project: Project }) {
  const app = () => isAppProject(props.project);
  // An app project opens on what it runs; a Zero project on its repository page.
  const href = () =>
    `/projects/${encodeURIComponent(props.project.slug)}${app() ? "/resources" : ""}`;
  return (
    <A
      href={href()}
      class="group block rounded-lg border border-border bg-card p-4 transition-colors hover:border-border-strong"
    >
      <div class="flex items-start justify-between gap-3">
        <div class="min-w-0">
          <p class="truncate font-medium group-hover:text-primary">{props.project.name}</p>
          <Show
            when={app()}
            fallback={
              <p class="mt-1 flex items-center gap-1 truncate text-xs text-muted-foreground">
                <GitBranch class="h-3 w-3 shrink-0" />
                {props.project.owner}/{props.project.repo}
              </p>
            }
          >
            <p class="mt-1 flex items-center gap-1 truncate text-xs text-muted-foreground">
              <Boxes class="h-3 w-3 shrink-0" />
              Apps and data, per environment
            </p>
          </Show>
        </div>
        <div class="flex shrink-0 items-center gap-1">
          <Badge>{app() ? "App project" : "Zero site"}</Badge>
          <StatusBadge status={props.project.status} />
        </div>
      </div>
      <p class="mt-4 text-xs text-muted-foreground">
        {props.project.visibility} · updated{" "}
        {new Date(props.project.updated_at).toLocaleDateString()}
      </p>
    </A>
  );
}

export default function Landing() {
  const navigate = useNavigate();
  const [data] = useLiveQuery(() => api.get<Listing>("/v1/projects"), topics);
  const [hosts] = createResource(() =>
    api.get<Host[]>("/v1/projects/hosts").catch(() => [] as Host[]),
  );
  return (
    <>
      <PageHeader
        title={me()?.workspace.name ?? "Projects"}
        description="What your team runs: app projects with their environments and resources, and Ever Zero sites in their own Git repositories."
        icon={<LayoutGrid class="h-4 w-4" />}
        actions={
          <Show when={can("projects:create")}>
            <Button onClick={() => navigate("/projects/new")}>
              <Plus class="h-4 w-4" /> New project
            </Button>
          </Show>
        }
      />
      <Show when={data()} fallback={<Spinner />}>
        {(d) => (
          <>
            <Show when={hosts()}>{(h) => <GitHostPrompt hosts={h()} />}</Show>
            <Show when={!d().registry && can("projects:manage")}>
              <Alert class="mb-6" title="No registry repo connected">
                Projects work without one, but connecting a <code>ever-workspace</code> repo keeps
                them in Git, where local <code>0 ui</code> sees the same list.{" "}
                <A href="/settings/registry" class="font-medium text-primary hover:underline">
                  Connect a registry
                </A>
              </Alert>
            </Show>
            <Show
              when={d().projects.length > 0}
              fallback={
                <EmptyState
                  title="No projects yet"
                  description="Create an app project for what you host (no repository needed), or an Ever Zero site backed by Git."
                  docs={{ page: "platform/projects" }}
                  icon={<FolderGit2 class="h-5 w-5" />}
                  action={
                    <Show when={can("projects:create")}>
                      <Button onClick={() => navigate("/projects/new")}>New project</Button>
                    </Show>
                  }
                />
              }
            >
              <div class="grid gap-4 sm:grid-cols-2 xl:grid-cols-3">
                <For each={d().projects}>{(p) => <ProjectCard project={p} />}</For>
              </div>
            </Show>
            <p class="mt-6 text-xs text-muted-foreground">
              Or work locally: <code>0 open {me()?.workspace.slug}</code>
            </p>
          </>
        )}
      </Show>
    </>
  );
}
