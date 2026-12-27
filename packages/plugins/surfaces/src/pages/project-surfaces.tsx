import { api, useLiveQuery, useParams, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  buttonVariants,
  cn,
  EmptyState,
  Loaded,
  Loading,
  NativeSelect,
  PageHeader,
  ProblemState,
} from "@ever-one/ui";
import CloudOff from "lucide-solid/icons/cloud-off";
import LayoutDashboard from "lucide-solid/icons/layout-dashboard";
import Lock from "lucide-solid/icons/lock";
import RefreshCw from "lucide-solid/icons/refresh-cw";
import SearchX from "lucide-solid/icons/search-x";
import TriangleAlert from "lucide-solid/icons/triangle-exclamation-point";
import Wrench from "lucide-solid/icons/wrench";
import { For, type JSX, Match, Show, Switch } from "solid-js";
import {
  navPages,
  normalizeRoute,
  type PagesAnswer,
  type Problem,
  sentence,
  surfaceHref,
  type View,
  type ViewAnswer,
} from "../view/model";
import { type RenderContext, ViewNodes } from "../view/render";

// ── /projects/:projectId/surfaces?route=&env= ───────────────────────────────

const ENVIRONMENTS = ["production", "preview", "development"];
const ENVIRONMENT_NAME = /^[a-z0-9-]{1,64}$/;

const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

/** No live topic: a view is a snapshot of the running app; Reload asks for a fresh one. */
const noTopics = () => [];

function query(params: Record<string, string | undefined>): string {
  const q = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) if (value) q.set(key, value);
  return q.toString();
}

function EnvironmentSelect(props: { value: string; onChange: (env: string) => void }) {
  return (
    <NativeSelect
      aria-label="Environment"
      class="w-44"
      value={props.value}
      onChange={(e) => props.onChange(e.currentTarget.value)}
    >
      <For each={ENVIRONMENTS}>{(env) => <option value={env}>{env}</option>}</For>
      <Show when={!ENVIRONMENTS.includes(props.value)}>
        <option value={props.value}>{props.value}</option>
      </Show>
    </NativeSelect>
  );
}

/** The app's pages, beside the view. */
function PagesNav(props: { pages: unknown; current: string; href: (route: string) => string }) {
  const groups = () => navPages(props.pages);
  return (
    <Show
      when={groups().length > 0}
      fallback={<p class="px-3 text-xs text-muted-foreground">The app lists no pages.</p>}
    >
      <nav aria-label="Dashboard pages" class="space-y-4">
        <For each={groups()}>
          {([group, pages]) => (
            <div class="space-y-0.5">
              <Show when={group}>
                <p class="px-3 pb-1 text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
                  {group}
                </p>
              </Show>
              <For each={pages}>
                {(page) => {
                  const active = () => page.route === props.current;
                  return (
                    // A plain anchor: the router takes the click, and `aria-current` stays ours
                    // (every page here shares one path; only `?route=` differs).
                    <a
                      href={props.href(page.route)}
                      aria-current={active() ? "page" : undefined}
                      title={page.plugin ? `${page.title} · ${page.plugin}` : page.title}
                      class={cn(
                        "flex items-center justify-between gap-2 rounded-sm px-3 py-1.5 text-sm transition-colors",
                        active()
                          ? "bg-surface-secondary font-medium text-foreground"
                          : "text-muted-foreground hover:bg-surface-secondary hover:text-foreground",
                      )}
                    >
                      <span class="truncate">{page.title}</span>
                      <Show when={page.live}>
                        <span class="h-1.5 w-1.5 shrink-0 rounded-full bg-success" title="Live" />
                      </Show>
                    </a>
                  );
                }}
              </For>
            </div>
          )}
        </For>
      </nav>
    </Show>
  );
}

/** The issues the server found, collapsed. */
function Issues(props: { issues: unknown }) {
  const list = () =>
    Array.isArray(props.issues) ? props.issues.filter((i) => typeof i === "string") : [];
  return (
    <Show when={list().length > 0}>
      <details class="mx-auto mt-4 max-w-xl rounded-lg border border-border px-3 py-2 text-left text-xs">
        <summary class="cursor-pointer font-medium">
          {list().length === 1 ? "1 issue" : `${list().length} issues`}
        </summary>
        <ul class="mt-2 space-y-1 font-mono text-muted-foreground">
          <For each={list()}>{(issue) => <li class="break-words">{issue}</li>}</For>
        </ul>
      </details>
    </Show>
  );
}

/** One of the server's named states, each with its own explanation. */
function ProblemView(props: {
  problem: Problem;
  env: string;
  slug: string;
  route: string;
  home: string;
  onRetry: () => void;
}) {
  const reason = () => sentence(props.problem.reason);
  const view = (): {
    icon: JSX.Element;
    title: string;
    description: string;
    action?: JSX.Element;
  } => {
    switch (props.problem.state) {
      case "not-configured":
        return {
          icon: <Wrench class="h-5 w-5" />,
          title: `Nothing is running in ${props.env}`,
          description: reason() || "Deploy this environment, and its dashboard shows up here.",
          action: (
            <a
              href={`/projects/${encodeURIComponent(props.slug)}/deployments`}
              class={buttonVariants({ variant: "secondary" })}
            >
              Go to deployments
            </a>
          ),
        };
      case "not-found":
        return {
          icon: <SearchX class="h-5 w-5" />,
          title: "This page doesn't exist",
          description: reason() || `The app has no page at ${props.route}.`,
          action:
            props.route === "/" ? undefined : (
              <a href={props.home} class={buttonVariants({ variant: "secondary" })}>
                Go to the dashboard home
              </a>
            ),
        };
      case "refused":
        return {
          icon: <Lock class="h-5 w-5" />,
          title: "The app doesn't show this to you",
          description: reason() || "Its own access rules hide this page from your account.",
        };
      case "cannot-connect":
        return {
          icon: <CloudOff class="h-5 w-5" />,
          title: "Can't reach the app's dashboard",
          description: reason() || "The project's runtime did not answer.",
          action: (
            <Button variant="secondary" onClick={() => props.onRetry()}>
              Try again
            </Button>
          ),
        };
      default:
        return {
          icon: <TriangleAlert class="h-5 w-5" />,
          title: "Something went wrong",
          description: reason() || "The dashboard answered in a way this page doesn't know.",
          action: (
            <Button variant="secondary" onClick={() => props.onRetry()}>
              Try again
            </Button>
          ),
        };
    }
  };
  return (
    <div>
      <EmptyState
        icon={view().icon}
        title={view().title}
        description={view().description}
        action={view().action}
      />
      <Issues issues={props.problem.issues} />
    </div>
  );
}

function ViewBody(props: { view: View; ctx: RenderContext }) {
  return (
    <article class="min-w-0 space-y-4">
      <div class="flex flex-wrap items-center gap-2">
        <h2 class="text-lg font-semibold">{props.view.title}</h2>
        <Show
          when={props.view.tier === "live"}
          fallback={
            <span title="Rendered from the app's cache">
              <Badge>Cached</Badge>
            </span>
          }
        >
          <span title="Rendered live by the app">
            <Badge tone="info">Live</Badge>
          </span>
        </Show>
        <code class="text-xs text-muted-foreground">{props.view.route}</code>
      </div>
      <ViewNodes nodes={props.view.nodes} ctx={props.ctx} />
    </article>
  );
}

function SurfacesView(props: { slug: string }) {
  const [search, setSearch] = useSearchParams();
  const route = () => normalizeRoute(typeof search.route === "string" ? search.route : "/");
  /** "" = the server's default (production). */
  const env = () =>
    typeof search.env === "string" && ENVIRONMENT_NAME.test(search.env) ? search.env : "";
  const envName = () => env() || "production";
  const href = (r: string) => surfaceHref(props.slug, r, env());

  const [pages, pagesControls] = useLiveQuery(
    () => api.get<PagesAnswer>(`/v1/surfaces/pages?${query({ project: props.slug, env: env() })}`),
    noTopics,
  );
  const [view, viewControls] = useLiveQuery(
    () =>
      api.get<ViewAnswer>(
        `/v1/surfaces/view?${query({ project: props.slug, route: route(), env: env() })}`,
      ),
    noTopics,
  );
  const reload = () => {
    pagesControls.refetch();
    viewControls.refetch();
  };
  /** Pages to list: only when the app answered with them (a problem shows once, in the view). */
  const listed = () => {
    if (pages.error) return null;
    const answer = pages();
    return answer && (answer.state === "ok" || answer.state === "empty") ? answer.pages : null;
  };
  const ctx = (): RenderContext => ({ slug: props.slug, route: route(), href });

  return (
    <>
      <PageHeader
        local="0 ui"
        title="Dashboard"
        description={`The app's own dashboard, as its runtime in ${envName()} serves it.`}
        icon={<LayoutDashboard class="h-4 w-4" />}
        actions={
          <>
            <EnvironmentSelect
              value={envName()}
              onChange={(v) => setSearch({ env: v === "production" ? undefined : v })}
            />
            <Button variant="secondary" onClick={reload}>
              <RefreshCw class="h-4 w-4" /> Reload
            </Button>
          </>
        }
      />
      {/* A refusal of the page itself (403, unknown project) is one state, not two. */}
      <Show
        when={!pages.error}
        fallback={
          <ProblemState
            error={pages.error}
            subject="this project's dashboard"
            onRetry={reload}
            notFound={PROJECT_NOT_FOUND}
          />
        }
      >
        <div
          class={cn(
            "grid gap-6",
            (pages.loading || listed()) && "lg:grid-cols-[13rem_minmax(0,1fr)]",
          )}
        >
          <Switch>
            <Match when={pages.loading && !pages.latest}>
              <aside class="hidden lg:block">
                <Loading />
              </aside>
            </Match>
            <Match when={listed()}>
              {(list) => (
                <aside class="lg:border-r lg:border-border lg:pr-4">
                  <PagesNav pages={list()} current={route()} href={href} />
                </aside>
              )}
            </Match>
          </Switch>
          <div class="min-w-0">
            <Loaded
              resource={view}
              subject="this project's dashboard"
              onRetry={viewControls.refetch}
              notFound={PROJECT_NOT_FOUND}
            >
              {(answer) => (
                <Show
                  when={answer().state === "ok" ? (answer() as { view: View }).view : null}
                  fallback={
                    <ProblemView
                      problem={answer() as Problem}
                      env={envName()}
                      slug={props.slug}
                      route={route()}
                      home={href("/")}
                      onRetry={viewControls.refetch}
                    />
                  }
                >
                  {(v) => <ViewBody view={v()} ctx={ctx()} />}
                </Show>
              )}
            </Loaded>
          </div>
        </div>
      </Show>
    </>
  );
}

export default function ProjectSurfaces() {
  const params = useParams<{ projectId: string }>();
  return (
    // Keyed: the queries and the route belong to one project.
    <Show when={params.projectId} keyed>
      {(slug) => <SurfacesView slug={slug} />}
    </Show>
  );
}
