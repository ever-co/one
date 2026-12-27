import {
  api,
  type ConfigWrite,
  gitNote,
  me,
  problemMessage,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  type BadgeTone,
  Button,
  Field,
  Loaded,
  NativeSelect,
  Section,
  StatusChip,
  type StatusTone,
  toast,
} from "@ever-one/ui";
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  onCleanup,
  type Resource,
  Show,
} from "solid-js";
import {
  isServerRunner,
  label,
  optionText,
  type PickerOption,
  partitionRunners,
  type Server,
  serverWarning,
} from "./model";

// ── API shapes ──────────────────────────────────────────────────────────────

type Status = "provisioned" | "selected-but-unprovisioned" | "local-default";
type Source = "project" | "team" | "default";

export interface Choice {
  selected: string | null;
  effective: string;
  source: Source;
  status: Status;
}

export interface ComputeView {
  runner: Choice;
  sandbox: Choice;
  /** The platform's runners, then the team's servers (`byo:<id>`). */
  runners: PickerOption[];
  sandboxes: PickerOption[];
  git?: ConfigWrite;
}

export interface ProjectCompute {
  slug: string;
  name: string;
  runner: Choice;
  sandbox: Choice;
}

type Kind = "runner" | "sandbox";

// ── live data ───────────────────────────────────────────────────────────────

export const topics = () => (me() ? [`compute:${me()?.workspace.id}`] : []);

/** The team's runner and sandbox, or one project's (`project` is read reactively). */
export function useComputeView(project?: () => string | undefined) {
  return useLiveQuery(() => {
    const slug = project?.();
    return api.get<ComputeView>(
      slug ? `/v1/compute?project=${encodeURIComponent(slug)}` : "/v1/compute",
    );
  }, topics);
}

/** How often a server's time-based status is re-read while the page is open. */
const STATUS_EVERY_MS = 30_000;

/**
 * The team's servers, live: re-fetched on `compute.servers_changed`, and every 30 s while the tab
 * is visible, because "online" means "heard from in the last 90 s". `now` ticks with it, so
 * "last seen" stays true between events.
 */
export function useServers() {
  const [servers, { refetch }] = useLiveQuery(
    () => api.get<Server[]>("/v1/compute/servers"),
    topics,
  );
  const [now, setNow] = createSignal(Date.now());
  const tick = () => {
    setNow(Date.now());
    refetch();
  };
  const timer = setInterval(() => {
    if (document.visibilityState !== "hidden") tick();
  }, STATUS_EVERY_MS);
  const onVisible = () => {
    if (document.visibilityState === "visible") tick();
  };
  document.addEventListener("visibilitychange", onVisible);
  onCleanup(() => {
    clearInterval(timer);
    document.removeEventListener("visibilitychange", onVisible);
  });
  /** The servers as far as known; empty while loading or when they could not be read. */
  const list = () => (servers.error ? [] : (servers() ?? []));
  return { servers, list, now, refetch };
}

export type ServersData = ReturnType<typeof useServers>;

// ── helpers ─────────────────────────────────────────────────────────────────

const STATUS: Record<Status, { label: string; tone: StatusTone }> = {
  provisioned: { label: "Provisioned", tone: "success" },
  "selected-but-unprovisioned": { label: "Not provisioned", tone: "warning" },
  "local-default": { label: "Local default", tone: "neutral" },
};

const SOURCE: Record<Source, { label: string; tone: BadgeTone }> = {
  project: { label: "Set for this project", tone: "primary" },
  team: { label: "Team default", tone: "info" },
  default: { label: "Installation default", tone: "neutral" },
};

function ChoiceBadges(props: { choice: Choice }) {
  const status = () => STATUS[props.choice.status] ?? STATUS["local-default"];
  const source = () => SOURCE[props.choice.source] ?? SOURCE.default;
  return (
    <>
      <Badge tone={source().tone}>{source().label}</Badge>
      <StatusChip tone={status().tone} label={status().label} />
    </>
  );
}

const KIND: Record<Kind, { title: string; description: string; plural: string }> = {
  runner: {
    title: "Runner",
    description: "Where agent sessions and the console run.",
    plural: "runners",
  },
  sandbox: {
    title: "Sandbox",
    description: "Where generated code executes, isolated from everything else.",
    plural: "sandboxes",
  },
};

/**
 * Picker entries keyed by id, so a live re-fetch (or a server's status changing its text) updates
 * them in place: re-created `<option>`s would drop the selection.
 */
function Options(props: { ids: string[]; value: string; text: (id: string) => string }) {
  return (
    <For each={props.ids}>
      {(id) => (
        <option value={id} selected={id === props.value}>
          {props.text(id)}
        </option>
      )}
    </For>
  );
}

function ChoiceSection(props: {
  kind: Kind;
  project?: string;
  choice: Choice;
  options: PickerOption[];
  servers: readonly Server[];
  editable: boolean;
  onSaved: () => void;
}) {
  const own = () => (props.project ? "project" : "team");
  const [value, setValue] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  // The picker follows what is saved when that changes; a live re-fetch of the same choice keeps
  // an unsaved pick.
  const saved = createMemo(() =>
    props.choice.source === own() ? (props.choice.selected ?? "") : "",
  );
  createEffect(() => setValue(saved()));
  const name = (id: string) => label(id, props.servers);
  const byId = createMemo(() => new Map(props.options.map((o) => [o.id, o])));
  const groups = createMemo(() => partitionRunners(props.options));
  const text = (id: string) => {
    const option = byId().get(id);
    return option ? optionText(option, props.servers) : name(id);
  };
  const picked = () => byId().get(value());
  const removedServer = () =>
    props.choice.status === "selected-but-unprovisioned" && isServerRunner(props.choice.effective);
  const warning = () =>
    props.kind === "runner" ? serverWarning(props.choice.effective, props.servers) : null;

  const save = async () => {
    setBusy(true);
    try {
      const result = await api.put<ComputeView>("/v1/compute", {
        project: props.project,
        [props.kind]: value() || null,
      });
      const now = result[props.kind];
      toast(`${KIND[props.kind].title}: ${name(now.effective)}`, {
        description: gitNote(result.git),
        tone: "success",
      });
      props.onSaved();
    } catch (error) {
      toast(`Could not change the ${props.kind}`, {
        description: problemMessage(error),
        tone: "danger",
      });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Section title={KIND[props.kind].title} description={KIND[props.kind].description}>
      <div class="flex flex-wrap items-center gap-2 text-sm">
        <span>
          Runs on <strong>{name(props.choice.effective)}</strong>
        </span>
        <ChoiceBadges choice={props.choice} />
      </div>
      <Show when={props.choice.status === "selected-but-unprovisioned"}>
        <Show
          when={removedServer()}
          fallback={
            <Alert tone="warning" class="mt-3" title="Selected, but not provisioned">
              {name(props.choice.selected ?? props.choice.effective)} is chosen, but this
              installation has not provisioned it. Provision it, or pick another {props.kind}.
            </Alert>
          }
        >
          <Alert tone="warning" class="mt-3" title="The chosen server was removed">
            {name(props.choice.effective)} no longer exists, so work can't start on it. Pick another
            runner.
          </Alert>
        </Show>
      </Show>
      <Show when={warning()}>
        {(w) => (
          <Alert tone="warning" class="mt-3" title={w().title}>
            {w().text}
          </Alert>
        )}
      </Show>
      <Show when={props.editable}>
        <div class="mt-4 flex max-w-xl flex-wrap items-end gap-3">
          <div class="min-w-56 flex-1">
            <Field
              label={props.project ? "Override" : "Team default"}
              for={`compute-${props.kind}`}
              hint={
                picked() && !picked()?.provisioned
                  ? "Not provisioned on this installation yet."
                  : undefined
              }
            >
              <NativeSelect
                id={`compute-${props.kind}`}
                onChange={(e) => setValue(e.currentTarget.value)}
              >
                <option value="" selected={value() === ""}>
                  {props.project ? "Use the team default" : "Installation default"}
                </option>
                {/* `kind` never changes for a section, so the groups are never re-created. */}
                <Show
                  when={props.kind === "runner"}
                  fallback={<Options ids={groups().builtIn} value={value()} text={text} />}
                >
                  <optgroup label="Runners">
                    <Options ids={groups().builtIn} value={value()} text={text} />
                  </optgroup>
                  <Show when={groups().servers.length > 0}>
                    <optgroup label="Servers">
                      <Options ids={groups().servers} value={value()} text={text} />
                    </optgroup>
                  </Show>
                </Show>
              </NativeSelect>
            </Field>
          </div>
          <Button variant="secondary" loading={busy()} onClick={() => void save()}>
            Save
          </Button>
        </div>
      </Show>
    </Section>
  );
}

export function ComputeChoices(props: {
  project?: string;
  editable: boolean;
  view: Resource<ComputeView>;
  refetch: () => void;
  /** Names the servers among the runners. */
  servers: readonly Server[];
}) {
  return (
    <Loaded
      resource={props.view}
      subject="compute settings"
      onRetry={props.refetch}
      notFound={
        props.project
          ? {
              title: "Project not found",
              description: "It may have been deleted, or it belongs to another team.",
            }
          : undefined
      }
    >
      {(v) => (
        <div class="grid gap-x-6 lg:grid-cols-2">
          <ChoiceSection
            kind="runner"
            project={props.project}
            choice={v().runner}
            options={v().runners}
            servers={props.servers}
            editable={props.editable}
            onSaved={props.refetch}
          />
          <ChoiceSection
            kind="sandbox"
            project={props.project}
            choice={v().sandbox}
            options={v().sandboxes}
            servers={props.servers}
            editable={props.editable}
            onSaved={props.refetch}
          />
        </div>
      )}
    </Loaded>
  );
}
