import { api, useLiveQuery, useSearchParams } from "@ever-one/plugin-sdk";
import { Card, CardContent, EmptyState, Loaded, PageHeader, StatusChip, Tabs } from "@ever-one/ui";
import AppWindow from "lucide-solid/icons/app-window";
import ExternalLink from "lucide-solid/icons/external-link";
import { createMemo, For, Show } from "solid-js";
import {
  type CatalogEntry,
  categories,
  categoryLabel,
  initials,
  modeLabel,
  openUrl,
  sortEntries,
  statusOf,
} from "../model";
import FromGitHub from "./from-github";
import NewApp from "./new-app";

/** One app's card: its tile, title and status, what it does, how it runs, where to open it. */
function AppCard(props: { app: CatalogEntry }) {
  const status = () => statusOf(props.app.status);
  return (
    <Card class="flex h-full flex-col">
      <CardContent class="flex flex-1 flex-col gap-3 p-5">
        <div class="flex items-start gap-3">
          <div
            class="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg border border-primary/20 bg-primary/10 text-sm font-semibold text-primary"
            aria-hidden="true"
          >
            {initials(props.app.catalog.title || props.app.name)}
          </div>
          <div class="min-w-0 flex-1">
            <h2 class="truncate text-base font-semibold">
              {props.app.catalog.title || props.app.name}
            </h2>
            <p class="text-xs text-muted-foreground">{categoryLabel(props.app.catalog.category)}</p>
          </div>
          <StatusChip tone={status().tone} label={status().label} />
        </div>
        <p class="text-sm">{props.app.catalog.tagline || props.app.description}</p>
        <dl class="mt-auto grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-xs">
          <dt class="text-muted-foreground">Runs as</dt>
          <dd>{props.app.modes.map(modeLabel).join(", ") || "—"}</dd>
          <dt class="text-muted-foreground">Source</dt>
          <dd class="truncate font-mono">{props.app.repo}</dd>
          <dt class="text-muted-foreground">License</dt>
          <dd>{props.app.license}</dd>
        </dl>
        <Show when={openUrl(props.app)}>
          {(url) => (
            <a
              href={url()}
              target="_blank"
              rel="noreferrer"
              class="inline-flex items-center gap-1 self-start text-sm font-medium text-primary hover:underline"
            >
              Open {props.app.catalog.title || props.app.name}
              <ExternalLink class="h-3.5 w-3.5" />
              <span class="sr-only"> (opens in a new tab)</span>
            </a>
          )}
        </Show>
      </CardContent>
    </Card>
  );
}

// ── /apps ───────────────────────────────────────────────────────────────────

/** The apps this installation hosts or announces (spec 021): the first tile of the Catalog. */
export default function CataloguePage() {
  const [search, setSearch] = useSearchParams<{ category?: string }>();
  const [apps, { refetch }] = useLiveQuery(
    () => api.get<CatalogEntry[]>("/v1/apps"),
    () => [],
  );
  const category = () => (typeof search.category === "string" ? search.category : "");
  return (
    <>
      <PageHeader
        title="Apps"
        description="Start a project on your computer, install a release or open an available app."
        actions={
          <>
            <FromGitHub />
            <NewApp />
          </>
        }
        icon={<AppWindow class="h-4 w-4" />}
      />
      <Loaded resource={apps} subject="apps" onRetry={refetch}>
        {(list) => {
          const all = createMemo(() => sortEntries(list()));
          const shown = () =>
            category() ? all().filter((a) => a.catalog.category === category()) : all();
          return (
            <Show
              when={all().length > 0}
              fallback={
                <EmptyState
                  icon={<AppWindow class="h-5 w-5" />}
                  title="No apps in the catalogue yet"
                  description="Apps appear here once this installation reads a catalogue of app manifests, or an app is registered through the API."
                />
              }
            >
              <Show when={categories(all()).length > 1}>
                <div class="mb-4">
                  <Tabs
                    segmented
                    value={category() || "all"}
                    onChange={(value) =>
                      setSearch({ category: value === "all" ? undefined : value })
                    }
                    tabs={[
                      { value: "all", label: "All" },
                      ...categories(all()).map((c) => ({ value: c, label: categoryLabel(c) })),
                    ]}
                  />
                </div>
              </Show>
              <Show
                when={shown().length > 0}
                fallback={
                  <p class="text-sm text-muted-foreground">
                    No app is in {categoryLabel(category())}.
                  </p>
                }
              >
                <ul class="grid gap-4 @2xl/main:grid-cols-2 @5xl/main:grid-cols-3">
                  <For each={shown()}>
                    {(app) => (
                      <li>
                        <AppCard app={app} />
                      </li>
                    )}
                  </For>
                </ul>
              </Show>
            </Show>
          );
        }}
      </Loaded>
    </>
  );
}
