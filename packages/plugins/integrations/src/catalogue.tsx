import { api, can, problemMessage, refusalCode } from "@ever-one/plugin-sdk";
import { Alert, Badge, Button, Dialog, Input, Section, Spinner, toast } from "@ever-one/ui";
import PackagePlus from "lucide-solid/icons/package-plus";
import Trash from "lucide-solid/icons/trash";
import { createMemo, createSignal, For, type Resource, Show } from "solid-js";
import { pluginPath } from "./config-dialog";
import {
  addablePlugins,
  type Catalog,
  type CatalogPlugin,
  type CatalogSkill,
  catalogSkills,
  declaredOnly,
  rankLabel,
} from "./model";
import { SecretBadge } from "./secret-badge";

// The framework's catalogue (R83): what `0 add` can install, from `@ever-zero/catalog` itself. Ever One
// adds nothing to it; adding and removing run on a runner like every other change.

const ADD_NOTE =
  "It runs 0 add on a runner and pushes ever.yml and the package files as you; the list updates after.";
const REMOVE_NOTE =
  "It runs 0 remove on a runner and pushes ever.yml and the package files as you; the list updates after.";

function PluginEntry(props: {
  plugin: CatalogPlugin;
  slug: string;
  bound: Map<string, string[]> | undefined;
  disabled: boolean;
  busy: boolean;
  onAdd: () => void;
}) {
  const p = () => props.plugin;
  return (
    <div class="flex flex-wrap items-start justify-between gap-4 py-3 first:pt-0 last:pb-0">
      <div class="min-w-0 flex-1 space-y-1">
        <div class="flex flex-wrap items-center gap-2">
          <span class="text-sm font-medium">{p().name}</span>
          <code class="break-all text-xs text-muted-foreground">{p().package}</code>
        </div>
        <Show when={p().description}>
          <p class="text-sm text-muted-foreground">{p().description}</p>
        </Show>
        <Show when={p().secrets.length > 0}>
          <div class="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
            <span>Reads secrets:</span>
            <For each={p().secrets}>
              {(name) => <SecretBadge name={name} slug={props.slug} bound={props.bound} />}
            </For>
          </div>
        </Show>
      </div>
      <Show when={can("integrations:write")}>
        <Button
          size="sm"
          variant="secondary"
          aria-label={`Add ${p().name}`}
          loading={props.busy}
          disabled={props.disabled}
          onClick={() => props.onAdd()}
        >
          <PackagePlus class="h-3.5 w-3.5" /> Add
        </Button>
      </Show>
    </div>
  );
}

function SkillEntry(props: {
  skill: CatalogSkill;
  disabled: boolean;
  busy: boolean;
  onAdd: () => void;
}) {
  const s = () => props.skill;
  return (
    <div class="flex flex-wrap items-start justify-between gap-4 py-3 first:pt-0 last:pb-0">
      <div class="min-w-0 flex-1 space-y-1">
        <div class="flex flex-wrap items-center gap-2">
          <span class="text-sm font-medium">{s().name}</span>
          <Show when={rankLabel(s().rank)}>
            {(label) => (
              <Badge tone={s().rank === "optional" ? undefined : "info"}>{label()}</Badge>
            )}
          </Show>
        </div>
        <p class="text-sm text-muted-foreground">{s().description}</p>
        <Show when={s().when}>
          <p class="text-xs text-muted-foreground">{s().when}</p>
        </Show>
      </div>
      <Show when={can("integrations:write")}>
        <Button
          size="sm"
          variant="secondary"
          aria-label={`Add the ${s().name} skill`}
          loading={props.busy}
          disabled={props.disabled}
          onClick={() => props.onAdd()}
        >
          <PackagePlus class="h-3.5 w-3.5" /> Add
        </Button>
      </Show>
    </div>
  );
}

/** The catalogue's plugins the project does not have yet, and its skills, with Add. */
export function Catalogue(props: {
  catalog: Resource<Catalog>;
  onRetry: () => void;
  slug: string;
  bound: Map<string, string[]> | undefined;
  /** A census or a change is running: wait for it. */
  locked: boolean;
  onSent: () => void;
  /** Asks to remove an added package the census cannot list. */
  onRemove: (name: string) => void;
}) {
  const [query, setQuery] = createSignal("");
  const [adding, setAdding] = createSignal<string | null>(null);
  const loaded = () => (props.catalog.error ? undefined : props.catalog());
  const plugins = createMemo(() => addablePlugins(loaded(), query()));
  const skills = createMemo(() => catalogSkills(loaded(), query()));
  const wired = createMemo(() => declaredOnly(loaded()));

  const add = async (name: string, label: string) => {
    setAdding(name);
    try {
      await api.post("/v1/integrations/add", { project: props.slug, name });
      toast(`Adding ${label}`, { description: ADD_NOTE, tone: "success" });
      props.onSent();
    } catch (error) {
      const code = refusalCode(error);
      toast(
        code === "already-installed"
          ? `${label} is already installed`
          : code === "busy"
            ? "Another change is running"
            : `Could not add ${label}`,
        { description: problemMessage(error), tone: "danger" },
      );
    } finally {
      setAdding(null);
    }
  };
  const disabled = () => props.locked || adding() !== null;

  return (
    <Section
      title="Add from the catalogue"
      description="The framework's own catalogue (@ever-zero/catalog): the plugins this project does not have yet, and the catalogue's skills. Adding runs 0 add on a runner."
    >
      <Show when={props.catalog.error}>
        <Alert tone="danger" title="The catalogue could not be loaded">
          <p class="mt-1">{problemMessage(props.catalog.error)}</p>
          <Button size="sm" variant="secondary" class="mt-3" onClick={() => props.onRetry()}>
            Try again
          </Button>
        </Alert>
      </Show>
      <Show when={props.catalog.loading && !loaded()}>
        <div class="flex items-center gap-2 text-sm text-muted-foreground">
          <Spinner class="h-3.5 w-3.5" /> Loading the catalogue…
        </div>
      </Show>
      <Show when={loaded()}>
        {(c) => (
          <>
            <div class="mb-4 space-y-1">
              <label for="catalogue-search" class="sr-only">
                Search the catalogue
              </label>
              <Input
                id="catalogue-search"
                type="search"
                placeholder="Search plugins and skills"
                value={query()}
                onInput={(e) => setQuery(e.currentTarget.value)}
              />
              <p class="text-xs text-muted-foreground">
                {c().catalog} {c().version}
                <Show when={!c().listed}> · Refresh the list above to hide what is installed.</Show>
              </p>
            </div>
            <Show when={wired().length > 0}>
              <div class="mb-6">
                <h3 class="mb-1 text-sm font-medium">Added, not listed by the framework</h3>
                <p class="mb-2 text-xs text-muted-foreground">
                  These are in ever.yml, but they have no plugin manifest, so the list above cannot
                  show them.
                </p>
                <div class="divide-y divide-border">
                  <For each={wired()}>
                    {(plugin) => (
                      <div class="flex flex-wrap items-center justify-between gap-4 py-3 first:pt-0 last:pb-0">
                        <div class="flex min-w-0 flex-wrap items-center gap-2">
                          <span class="text-sm font-medium">{plugin.name}</span>
                          <code class="break-all text-xs text-muted-foreground">
                            {plugin.package}
                          </code>
                        </div>
                        <Show when={can("integrations:write")}>
                          <Button
                            size="sm"
                            variant="ghost"
                            aria-label={`Remove ${plugin.name}`}
                            disabled={disabled()}
                            onClick={() => props.onRemove(plugin.package)}
                          >
                            <Trash class="h-3.5 w-3.5" />
                          </Button>
                        </Show>
                      </div>
                    )}
                  </For>
                </div>
              </div>
            </Show>
            <For each={plugins()}>
              {([group, items]) => (
                <div class="mb-6">
                  <h3 class="mb-2 text-sm font-medium">{group}</h3>
                  <div class="divide-y divide-border">
                    <For each={items}>
                      {(plugin) => (
                        <PluginEntry
                          plugin={plugin}
                          slug={props.slug}
                          bound={props.bound}
                          disabled={disabled()}
                          busy={adding() === plugin.package}
                          onAdd={() => void add(plugin.package, plugin.name)}
                        />
                      )}
                    </For>
                  </div>
                </div>
              )}
            </For>
            <Show when={skills().length > 0}>
              <h3 class="mb-1 text-sm font-medium">Skills</h3>
              <p class="mb-2 text-xs text-muted-foreground">
                Adding pulls a skill into .ever/skills/. One that is there already stays as it is.
              </p>
              <div class="divide-y divide-border">
                <For each={skills()}>
                  {(skill) => (
                    <SkillEntry
                      skill={skill}
                      disabled={disabled()}
                      busy={adding() === skill.name}
                      onAdd={() => void add(skill.name, skill.name)}
                    />
                  )}
                </For>
              </div>
            </Show>
            <Show when={plugins().length === 0 && skills().length === 0}>
              <p class="text-sm text-muted-foreground">
                {query().trim()
                  ? `Nothing in the catalogue matches “${query().trim()}”.`
                  : "Every plugin in the catalogue is installed."}
              </p>
            </Show>
          </>
        )}
      </Show>
    </Section>
  );
}

/** Confirms `0 remove`: unlike disable, it drops the `plugins:` entry and the package. */
export function RemoveDialog(props: {
  /** The package. */
  name: string;
  slug: string;
  /** A census or a change is running: wait for it. */
  locked: boolean;
  onClose: () => void;
  onSent: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const remove = async () => {
    setBusy(true);
    try {
      await api.post(pluginPath(props.name, "remove"), { project: props.slug });
      toast(`Removing ${props.name}`, { description: REMOVE_NOTE, tone: "success" });
      props.onSent();
      props.onClose();
    } catch (error) {
      toast(`Could not remove ${props.name}`, {
        description: problemMessage(error),
        tone: "danger",
      });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Remove ${props.name}?`}
      description="0 remove drops its plugins: entry from ever.yml and uninstalls the package. To keep it installed but off, disable it instead."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button
            variant="destructive"
            loading={busy()}
            disabled={props.locked}
            title={props.locked ? "Another change is running." : undefined}
            onClick={() => void remove()}
          >
            Remove
          </Button>
        </>
      }
    />
  );
}
