import { A, api, useNavigate, useSearchParams } from "@ever-one/plugin-sdk";
import { Badge, Button, Card, EmptyState, Input, Loaded, PageHeader } from "@ever-one/ui";
import FolderGit2 from "lucide-solid/icons/folder-git-2";
import Globe from "lucide-solid/icons/globe";
import Rocket from "lucide-solid/icons/rocket";
import SearchIcon from "lucide-solid/icons/search";
import SearchX from "lucide-solid/icons/search-x";
import UserRound from "lucide-solid/icons/user-round";
import Zap from "lucide-solid/icons/zap";
import {
  type Component,
  createEffect,
  createMemo,
  createResource,
  createSignal,
  For,
  on,
  Show,
} from "solid-js";
import { Dynamic } from "solid-js/web";
import {
  emptyMessage,
  groupResults,
  internalHref,
  MAX_QUERY,
  normalizeQuery,
  PAGE_LIMIT,
  type ResultGroup,
  type SearchResponse,
  type SearchResult,
  searchPath,
} from "../model";

// ── /search?q= ──────────────────────────────────────────────────────────────

const ICONS: Record<string, Component<{ class?: string }>> = {
  project: FolderGit2,
  deployment: Rocket,
  domain: Globe,
  member: UserRound,
  action: Zap,
};

const iconFor = (kind: string) => ICONS[kind] ?? SearchIcon;

function ResultRow(props: { result: SearchResult }) {
  const href = () => internalHref(props.result.href);
  const action = () => props.result.kind === "action";
  return (
    <li class="flex items-start gap-3 px-4 py-3">
      <Dynamic
        component={iconFor(props.result.kind)}
        class="mt-0.5 h-4 w-4 shrink-0 text-muted-foreground"
        aria-hidden="true"
      />
      <div class="min-w-0 flex-1">
        <Show
          when={href()}
          fallback={
            <span class={action() ? "font-mono text-sm font-medium" : "text-sm font-medium"}>
              {props.result.title}
            </span>
          }
        >
          {(to) => (
            <A href={to()} class="text-sm font-medium hover:text-primary hover:underline">
              {props.result.title}
            </A>
          )}
        </Show>
        <Show when={props.result.subtitle}>
          <p class="truncate text-xs text-muted-foreground">{props.result.subtitle}</p>
        </Show>
        <Show when={action()}>
          <p class="mt-1 text-xs text-subtle-foreground">
            An action you can run: ask the assistant to run it for you.
          </p>
        </Show>
      </div>
    </li>
  );
}

function Group(props: { group: ResultGroup }) {
  const id = () => `search-group-${props.group.kind}`;
  return (
    <section class="mb-6" aria-labelledby={id()}>
      <h2 id={id()} class="mb-2 flex items-center gap-2 text-sm font-semibold">
        <Dynamic component={iconFor(props.group.kind)} class="h-4 w-4" aria-hidden="true" />
        {props.group.label}
        <Badge>{props.group.results.length}</Badge>
      </h2>
      <Card>
        <ul class="divide-y divide-border">
          <For each={props.group.results}>{(result) => <ResultRow result={result} />}</For>
        </ul>
      </Card>
    </section>
  );
}

export default function SearchPage() {
  const [params, setParams] = useSearchParams();
  const navigate = useNavigate();
  const q = createMemo(() => normalizeQuery(params.q));

  // A blank search has nowhere to go: back to the start.
  createEffect(() => {
    if (!q()) navigate("/", { replace: true });
  });

  const [answer, { refetch }] = createResource(q, (query) =>
    api.get<SearchResponse>(searchPath(query, PAGE_LIMIT)),
  );
  const [draft, setDraft] = createSignal(q());
  createEffect(on(q, (value) => setDraft(value), { defer: true }));

  const submit = (event: SubmitEvent) => {
    event.preventDefault();
    const next = normalizeQuery(draft());
    if (next) setParams({ q: next });
    else navigate("/");
  };

  return (
    <>
      <PageHeader
        title="Search"
        description="Projects, members, domains, deployments and actions in this team that you can see."
        icon={<SearchIcon class="h-4 w-4" />}
      />
      <search>
        <form method="get" action="/search" class="mb-6 flex max-w-xl gap-2" onSubmit={submit}>
          <Input
            type="search"
            name="q"
            aria-label="Search"
            placeholder="Search projects, members, domains…"
            maxLength={MAX_QUERY}
            value={draft()}
            onInput={(e) => setDraft(e.currentTarget.value)}
          />
          <Button type="submit" variant="secondary">
            Search
          </Button>
        </form>
      </search>
      <Show when={q()}>
        <Loaded resource={answer} subject="search" onRetry={refetch}>
          {(found) => (
            <Show
              when={found().results.length > 0}
              fallback={
                <div role="status">
                  <EmptyState
                    icon={<SearchX class="h-5 w-5" />}
                    title={emptyMessage(q())}
                    description="Search looks at names, slugs and descriptions of what this team holds. Try fewer or other words."
                  />
                </div>
              }
            >
              <p class="sr-only" role="status">
                {found().results.length} results for {q()}
              </p>
              <For each={groupResults(found().results)}>{(group) => <Group group={group} />}</For>
            </Show>
          )}
        </Loaded>
      </Show>
    </>
  );
}
