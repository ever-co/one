import {
  api,
  can,
  me,
  problemMessage,
  refusalCode,
  useLiveQuery,
  useParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  EmptyState,
  formatDateTime,
  Loaded,
  PageHeader,
  Section,
  Spinner,
  Switch as Toggle,
  toast,
} from "@ever-one/ui";
import Puzzle from "lucide-solid/icons/puzzle";
import RefreshCw from "lucide-solid/icons/refresh-cw";
import SlidersHorizontal from "lucide-solid/icons/sliders-horizontal";
import Trash from "lucide-solid/icons/trash";
import { createMemo, createResource, createSignal, For, Match, Show, Switch } from "solid-js";
import { Catalogue, RemoveDialog } from "../catalogue";
import { ConfigDialog, pluginPath } from "../config-dialog";
import {
  type BoundSecret,
  boundEnvironments,
  type Catalog,
  degradation,
  extraFields,
  groupPlugins,
  type InstalledPlugin,
  kindLabel,
  type LastResult,
  removable,
  restartNote,
  resultTitle,
  type Snapshot,
  secretNames,
  toggleable,
} from "../model";
import { SecretBadge } from "../secret-badge";

// ── /projects/:projectId/integrations ───────────────────────────────────────

const topics = () => (me() ? [`integrations:${me()?.workspace.id}`] : []);

const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

const ASYNC_NOTE = "It runs on a runner and is pushed to ever.yml as you; the list updates after.";

function LastResultAlert(props: { last: LastResult }) {
  const note = () => restartNote(props.last.result);
  const field = (key: string) => {
    const r = props.last.result;
    if (typeof r !== "object" || r === null) return null;
    const text = (r as Record<string, unknown>)[key];
    return typeof text === "string" && text ? text : null;
  };
  const reason = () => field("error") ?? field("message");
  return (
    <Alert
      tone={props.last.ok ? (props.last.warning ? "warning" : "success") : "danger"}
      class="mb-6"
      title={resultTitle(props.last)}
    >
      <Show when={note()}>
        <p class="mt-1">{note()}</p>
      </Show>
      <Show when={props.last.warning}>
        <p class="mt-1">{props.last.warning}</p>
      </Show>
      <Show when={!props.last.ok && reason()}>
        <p class="mt-1 text-xs">{reason()}</p>
      </Show>
      <Show when={!props.last.ok && field("hint")}>
        <p class="mt-1 text-xs">{field("hint")}</p>
      </Show>
    </Alert>
  );
}

function PluginRow(props: {
  plugin: InstalledPlugin;
  slug: string;
  /** name → environments holding it (R83); `undefined` when the listing cannot be read. */
  bound: Map<string, string[]> | undefined;
  /** A census or a change is running: wait for it. */
  locked: boolean;
  busy: boolean;
  onToggle: (enable: boolean) => void;
  onConfigure: () => void;
  /** A catalogue package, which the platform may remove (`0 remove`). */
  removable: boolean;
  onRemove: () => void;
}) {
  const p = () => props.plugin;
  const degraded = () => degradation(p());
  const extra = () => extraFields(p());
  const secrets = () => secretNames(p().secretDescriptors);
  const waiting = () =>
    props.locked ? "A change is running; the list refreshes when it is done." : undefined;
  return (
    <div class="flex flex-wrap items-start justify-between gap-4 py-4 first:pt-0 last:pb-0">
      <div class="min-w-0 flex-1 space-y-1">
        <div class="flex flex-wrap items-center gap-2">
          <code class="text-sm font-medium break-all">{p().name}</code>
          <Badge>{kindLabel(p().kind)}</Badge>
          <Show when={typeof p().enabled === "boolean"}>
            <Show when={p().enabled} fallback={<Badge>Disabled</Badge>}>
              <Badge tone="success">Enabled</Badge>
            </Show>
          </Show>
          <Show when={degraded()}>
            <Badge tone="warning">Degraded</Badge>
          </Show>
        </div>
        <Show when={typeof p().description === "string" && p().description}>
          <p class="text-sm text-muted-foreground">{p().description}</p>
        </Show>
        <Show when={degraded()?.reason}>
          <p class="text-xs text-amber-700 dark:text-amber-400">{degraded()?.reason}</p>
        </Show>
        <Show when={secrets().length > 0}>
          <div class="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
            <span>Reads secrets:</span>
            <For each={secrets()}>
              {(s) => (
                <SecretBadge
                  name={s.name}
                  description={s.description}
                  slug={props.slug}
                  bound={props.bound}
                />
              )}
            </For>
          </div>
        </Show>
        <Show when={extra().length > 0}>
          <details class="text-xs">
            <summary class="cursor-pointer text-muted-foreground hover:text-foreground">
              More
            </summary>
            <dl class="mt-1 grid grid-cols-[minmax(0,auto)_minmax(0,1fr)] gap-x-4 gap-y-0.5">
              <For each={extra()}>
                {(f) => (
                  <>
                    <dt class="font-mono text-muted-foreground">{f.key}</dt>
                    <dd class="min-w-0 break-words">{f.text}</dd>
                  </>
                )}
              </For>
            </dl>
          </details>
        </Show>
      </div>
      <div class="flex shrink-0 items-center gap-3" title={waiting()}>
        <Switch>
          <Match when={!toggleable(p())}>
            <span class="text-xs text-muted-foreground">
              {p().deployerConfigurable === false && p().kind !== "library" && p().kind !== "docs"
                ? "Changed in the repository"
                : "Always on"}
            </span>
          </Match>
          <Match when={can("integrations:write")}>
            <Show when={props.busy}>
              <Spinner class="h-3.5 w-3.5 text-muted-foreground" />
            </Show>
            <Toggle
              label={p().enabled ? "On" : "Off"}
              checked={p().enabled === true}
              disabled={props.locked || props.busy}
              onChange={(enable) => props.onToggle(enable)}
            />
            <Button
              size="sm"
              variant="secondary"
              disabled={props.locked || props.busy}
              onClick={() => props.onConfigure()}
            >
              <SlidersHorizontal class="h-3.5 w-3.5" /> Configure
            </Button>
            <Show when={props.removable}>
              <Button
                size="sm"
                variant="ghost"
                aria-label={`Remove ${p().name}`}
                title="Uninstall it (0 remove); disable keeps it installed"
                disabled={props.locked || props.busy}
                onClick={() => props.onRemove()}
              >
                <Trash class="h-3.5 w-3.5" />
              </Button>
            </Show>
          </Match>
        </Switch>
      </div>
    </div>
  );
}

function IntegrationsView(props: { slug: string }) {
  const [snapshot, { refetch }] = useLiveQuery(
    () => api.get<Snapshot>(`/v1/integrations?project=${encodeURIComponent(props.slug)}`),
    topics,
  );
  const [refreshing, setRefreshing] = createSignal(false);
  const [busy, setBusy] = createSignal<string | null>(null);
  const [configuring, setConfiguring] = createSignal<InstalledPlugin | null>(null);
  const [removing, setRemoving] = createSignal<string | null>(null);
  const current = () => (snapshot.error ? undefined : snapshot());
  const groups = createMemo(() => groupPlugins(current()?.plugins));
  // The framework's catalogue, re-marked only when the census changes (a string key: the
  // snapshot itself is a new object on every event).
  const [catalog, { refetch: refetchCatalog }] = createResource(
    () => `${props.slug}\n${current()?.refreshed_at ?? ""}\n${current()?.updated_at ?? ""}`,
    () => api.get<Catalog>(`/v1/integrations/catalog?project=${encodeURIComponent(props.slug)}`),
  );
  const catalogue = () => (catalog.error ? undefined : catalog());
  // R83: which of the names plugins read this project sets (names only; failures show nothing).
  const [secretListing] = createResource(
    () => props.slug,
    (slug) =>
      api
        .get<{ secrets: BoundSecret[] }>(`/v1/secrets?project=${encodeURIComponent(slug)}`)
        .catch(() => undefined),
  );
  const [teamListing] = createResource(() =>
    api.get<{ secrets: BoundSecret[] }>("/v1/secrets").catch(() => undefined),
  );
  const bound = createMemo(() => boundEnvironments(secretListing(), teamListing()));
  // The server's view: a run that never reported stops holding the project after a while.
  const locked = () => current()?.busy ?? current()?.state === "refreshing";

  const refresh = async () => {
    setRefreshing(true);
    try {
      await api.post("/v1/integrations/refresh", { project: props.slug });
      refetch();
    } catch (error) {
      toast("Could not refresh the list", { description: problemMessage(error), tone: "danger" });
    } finally {
      setRefreshing(false);
    }
  };

  const toggle = async (plugin: InstalledPlugin, enable: boolean) => {
    setBusy(plugin.name);
    try {
      await api.post(pluginPath(plugin.name, enable ? "enable" : "disable"), {
        project: props.slug,
      });
      toast(`${enable ? "Enabling" : "Disabling"} ${plugin.name}`, {
        description: ASYNC_NOTE,
        tone: "success",
      });
      refetch();
    } catch (error) {
      toast(
        refusalCode(error) === "not-selectable"
          ? "Library and docs plugins have no toggle"
          : `Could not ${enable ? "enable" : "disable"} ${plugin.name}`,
        { description: problemMessage(error), tone: "danger" },
      );
    } finally {
      setBusy(null);
    }
  };

  const refreshButton = (variant: "default" | "secondary") => (
    <Button
      variant={variant}
      loading={refreshing()}
      disabled={locked()}
      title={locked() ? "A refresh is already running." : undefined}
      onClick={() => void refresh()}
    >
      <RefreshCw class="h-4 w-4" /> Refresh
    </Button>
  );

  return (
    <>
      <PageHeader
        local="0 plugin list"
        title="Integrations"
        description="This project's framework plugins, through the framework's own 0 plugin. Changes run on a runner and are pushed to ever.yml as you."
        icon={<Puzzle class="h-4 w-4" />}
        actions={<Show when={current()}>{refreshButton("secondary")}</Show>}
      />
      <Loaded
        resource={snapshot}
        subject="integrations"
        onRetry={refetch}
        notFound={PROJECT_NOT_FOUND}
      >
        {(s) => (
          <>
            <p class="mb-4 text-xs text-muted-foreground">
              <Show when={s().refreshed_at} fallback="Not listed yet.">
                Listed {formatDateTime(s().refreshed_at)}.
              </Show>
            </p>
            <Show when={s().state === "refreshing" && groups().length > 0}>
              <Alert tone="info" class="mb-6">
                <span class="inline-flex items-center gap-2 font-medium">
                  <Spinner class="h-3.5 w-3.5" /> Refreshing…
                </span>
                <p class="mt-1 text-xs">
                  The framework is listing its plugins on a runner. Changes wait until it is done.
                </p>
              </Alert>
            </Show>
            <Show when={s().state === "failed"}>
              <Alert tone="danger" class="mb-6" title="The plugin list could not be refreshed">
                <Show when={s().error}>
                  <p class="mt-1">{s().error}</p>
                </Show>
                <Button size="sm" variant="secondary" class="mt-3" onClick={() => void refresh()}>
                  Try again
                </Button>
              </Alert>
            </Show>
            <Show when={s().state !== "failed" && s().error && !s().last_result}>
              <Alert tone="warning" class="mb-6" title="The last change failed">
                <p class="mt-1">{s().error}</p>
              </Alert>
            </Show>
            <Show when={s().last_result}>{(last) => <LastResultAlert last={last()} />}</Show>
            <Switch>
              <Match when={groups().length > 0}>
                <For each={groups()}>
                  {([category, plugins]) => (
                    <Section title={category}>
                      <div class="divide-y divide-border">
                        <For each={plugins}>
                          {(plugin) => (
                            <PluginRow
                              plugin={plugin}
                              slug={props.slug}
                              bound={bound()}
                              locked={locked()}
                              busy={busy() === plugin.name}
                              onToggle={(enable) => void toggle(plugin, enable)}
                              onConfigure={() => setConfiguring(plugin)}
                              removable={removable(catalogue(), plugin.name)}
                              onRemove={() => setRemoving(plugin.name)}
                            />
                          )}
                        </For>
                      </div>
                    </Section>
                  )}
                </For>
              </Match>
              <Match when={s().state === "refreshing"}>
                <EmptyState
                  icon={<Spinner class="h-5 w-5" />}
                  title="Refreshing…"
                  description="The framework is listing its plugins on a runner. This takes a moment."
                />
              </Match>
              <Match when={s().state === "empty"}>
                <EmptyState
                  icon={<Puzzle class="h-5 w-5" />}
                  title="No plugin list yet"
                  description="Ever One asks the framework for its plugins with 0 plugin list, on a runner in the project's checkout."
                  action={refreshButton("default")}
                />
              </Match>
              <Match when={s().state === "ready"}>
                <EmptyState
                  icon={<Puzzle class="h-5 w-5" />}
                  title="No framework plugins"
                  description="The project's framework reports no plugins installed."
                />
              </Match>
            </Switch>
            <Catalogue
              catalog={catalog}
              onRetry={() => void refetchCatalog()}
              slug={props.slug}
              bound={bound()}
              locked={locked()}
              onSent={refetch}
              onRemove={setRemoving}
            />
          </>
        )}
      </Loaded>
      <Show when={configuring()} keyed>
        {(plugin) => (
          <ConfigDialog
            plugin={plugin}
            slug={props.slug}
            onClose={() => setConfiguring(null)}
            onSent={refetch}
          />
        )}
      </Show>
      <Show when={removing()} keyed>
        {(name) => (
          <RemoveDialog
            name={name}
            slug={props.slug}
            locked={locked()}
            onClose={() => setRemoving(null)}
            onSent={refetch}
          />
        )}
      </Show>
    </>
  );
}

export default function ProjectIntegrations() {
  const params = useParams<{ projectId: string }>();
  return (
    // Keyed: the snapshot and any open dialog belong to one project.
    <Show when={params.projectId} keyed>
      {(slug) => <IntegrationsView slug={slug} />}
    </Show>
  );
}
