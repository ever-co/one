import {
  A,
  actionsFor,
  can,
  installedPlugins,
  type ResourceAction,
  tabsFor,
  useBreadcrumb,
  useLiveQuery,
  useNavigate,
  useParams,
} from "@ever-one/plugin-sdk";
import { Button, buttonVariants, EmptyState, Loaded, Loading, TabPanel, Tabs } from "@ever-one/ui";
import ArrowLeft from "lucide-solid/icons/arrow-left";
import SearchX from "lucide-solid/icons/search-x";
import { createMemo, For, Show, Suspense } from "solid-js";
import { Dynamic } from "solid-js/web";
import {
  PROJECT_NOT_FOUND,
  type Resource,
  ResourceHeader,
  resourceHref,
  resources,
  topics,
} from "../shared";

// ── /projects/:projectId/env/:env/r/:name/:tab? ─────────────────────────────

/** A plugin's action as a button of the page's actions bar. */
function ActionButton(props: { action: ResourceAction; resource: Resource }) {
  return (
    <Show
      when={props.action.href}
      fallback={
        <Button
          size="sm"
          variant={props.action.destructive ? "destructive" : "secondary"}
          onClick={() => props.action.run?.(props.resource)}
        >
          {props.action.label}
        </Button>
      }
    >
      {(href) => (
        <A
          href={href()(props.resource)}
          class={buttonVariants({ variant: "secondary", size: "sm" })}
        >
          {props.action.label}
        </A>
      )}
    </Show>
  );
}

function ResourceView(props: {
  slug: string;
  resource: Resource;
  tab: string | undefined;
  refetch: () => void;
}) {
  const navigate = useNavigate();
  // The tabs and actions come from the registry: this plugin's own and any other plugin's that
  // names this kind (spec 046 decision 10). A tab someone may not use is not shown.
  const tabs = createMemo(() => tabsFor(installedPlugins(), props.resource, can));
  const actions = createMemo(() => actionsFor(installedPlugins(), props.resource, can));
  // An unknown tab (a stale link, a tab this kind does not have) falls back to the first.
  const active = () => tabs().find((t) => t.id === props.tab)?.id ?? tabs()[0]?.id ?? "";
  const href = (tab?: string) =>
    resourceHref(props.slug, props.resource.environment, props.resource.name, tab);
  // The header's trail ends in the resource: team / project / environment / Resources / web.
  useBreadcrumb(() => [{ label: props.resource.name }]);

  return (
    <>
      <A
        href={`/projects/${encodeURIComponent(props.slug)}/resources`}
        // Where the header is too narrow for the page's crumbs, this is the way back.
        class="mb-4 inline-flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground lg:hidden"
      >
        <ArrowLeft class="h-3 w-3" /> Resources
      </A>
      <div class="mb-6">
        <ResourceHeader
          heading
          resource={props.resource}
          actions={
            <Show when={actions().length > 0}>
              <div class="flex flex-wrap items-center gap-2">
                <For each={actions()}>
                  {(action) => <ActionButton action={action} resource={props.resource} />}
                </For>
              </div>
            </Show>
          }
        />
      </div>
      <Tabs
        value={active()}
        onChange={(tab) => navigate(href(tab))}
        tabs={tabs().map((t) => ({ value: t.id, label: t.label }))}
      >
        <For each={tabs()}>
          {(tab) => (
            <TabPanel value={tab.id} class="mt-4 focus-visible:outline-none">
              <Suspense fallback={<Loading />}>
                <Dynamic
                  component={tab.component}
                  resource={props.resource}
                  project={props.slug}
                  refetch={props.refetch}
                />
              </Suspense>
            </TabPanel>
          )}
        </For>
      </Tabs>
    </>
  );
}

function Resolve(props: { slug: string; env: string; name: string; tab: string | undefined }) {
  // The environment's resources, live: a change made anywhere shows here without a reload.
  const [list, { refetch }] = useLiveQuery(
    () => resources(props.slug, { environment: props.env }),
    topics,
  );
  return (
    <Loaded
      resource={list}
      subject="this resource"
      onRetry={refetch}
      notFound={PROJECT_NOT_FOUND}
      problemLevel={1}
    >
      {(items) => (
        <Show
          when={items().find((r) => r.name === props.name)}
          fallback={
            <EmptyState
              level={1}
              icon={<SearchX class="h-5 w-5" />}
              title="Resource not found"
              description={`Nothing named ${props.name} runs in ${props.env}. It may have been renamed or deleted; a deleted resource can be restored for 7 days.`}
              action={
                <div class="flex flex-wrap justify-center gap-2">
                  <A
                    href={`/projects/${encodeURIComponent(props.slug)}/resources`}
                    class={buttonVariants()}
                  >
                    All resources
                  </A>
                  <A
                    href={`/projects/${encodeURIComponent(props.slug)}/resources?view=deleted`}
                    class={buttonVariants({ variant: "secondary" })}
                  >
                    Deleted resources
                  </A>
                </div>
              }
            />
          }
        >
          {(found) => (
            <ResourceView slug={props.slug} resource={found()} tab={props.tab} refetch={refetch} />
          )}
        </Show>
      )}
    </Loaded>
  );
}

export default function ResourcePage() {
  const params = useParams<{ projectId: string; env: string; name: string; tab?: string }>();
  // Keyed on the resource's address: another resource is another page, with its own queries.
  const key = () => `${params.projectId}/${params.env}/${params.name}`;
  return (
    <Show when={key()} keyed>
      {(_key) => (
        <Resolve slug={params.projectId} env={params.env} name={params.name} tab={params.tab} />
      )}
    </Show>
  );
}
