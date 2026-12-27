import {
  A,
  ApiProblem,
  api,
  type ConfigWrite,
  can,
  gitNote,
  me,
  problemMessage,
  useLiveQuery,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  type BadgeTone,
  Button,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  Section,
  Table,
  Tabs,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Download from "lucide-solid/icons/download";
import KeyRound from "lucide-solid/icons/key-round";
import Plus from "lucide-solid/icons/plus";
import { createEffect, createResource, createSignal, For, Show } from "solid-js";

// ── API shapes ──────────────────────────────────────────────────────────────

type Source = "project" | "team" | "default";

interface SecretMeta {
  name: string;
  environment: string;
  readable: boolean;
  updated_at: string | null;
}

interface Listing {
  backend: string;
  source: Source;
  readable: boolean;
  git_backend: string | null;
  divergent: boolean;
  secrets: SecretMeta[];
}

interface Backend {
  id: string;
  configured: boolean;
  readable: boolean | null;
}

interface Selection {
  backend: string;
  source: Source;
  git: ConfigWrite | null;
}

export interface Posture {
  team_default: string | null;
  projects: { slug: string; name: string; backend: string; source: Source }[];
}

// ── helpers ─────────────────────────────────────────────────────────────────

const ENVIRONMENTS = ["production", "preview", "development"];
const SECRET_NAME = /^[A-Z_][A-Z0-9_]*$/;
const ENVIRONMENT_NAME = /^[a-z0-9-]+$/;

export const topics = () => (me() ? [`secrets:${me()?.workspace.id}`] : []);

const BACKEND_LABEL: Record<string, string> = {
  ever: "Ever One",
  openbao: "OpenBao",
  github: "GitHub",
  doppler: "Doppler",
};

export function backendLabel(id: string | null | undefined): string {
  return id ? (BACKEND_LABEL[id] ?? id) : "the installation default";
}

const SOURCE: Record<Source, { label: string; tone: BadgeTone }> = {
  project: { label: "Set for this project", tone: "primary" },
  team: { label: "Team default", tone: "info" },
  default: { label: "Installation default", tone: "neutral" },
};

export function SourceBadge(props: { source: Source }) {
  const s = () => SOURCE[props.source] ?? SOURCE.default;
  return <Badge tone={s().tone}>{s().label}</Badge>;
}

const PROJECT_NOT_FOUND = {
  title: "Project not found",
  description: "It may have been deleted, or it belongs to another team.",
};

/** A failed mutation, explained in the backend's terms. */
function fail(action: string, error: unknown, backend: string) {
  if (error instanceof ApiProblem && error.kind === "backend-unsupported") {
    toast(`This backend can't ${action}`, { description: problemMessage(error), tone: "danger" });
  } else if (error instanceof ApiProblem && error.kind === "backend-token-unavailable") {
    toast(`Connect ${backendLabel(backend)} to ${action}`, {
      description: "Ever One writes there as you. Connect it under Git & registry, then try again.",
      tone: "danger",
    });
  } else {
    toast(`Could not ${action}`, { description: problemMessage(error), tone: "danger" });
  }
}

function query(params: Record<string, string | undefined>): string {
  const q = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) if (value) q.set(key, value);
  return q.toString();
}

/** `.env` text: bare when safe, single-quoted when literal, double-quoted with escapes otherwise. */
function dotenv(values: Record<string, string>): string {
  const line = (name: string, value: string) => {
    if (/^[\w.\-/:@+,]*$/.test(value)) return `${name}=${value}`;
    if (!/['\r\n]/.test(value)) return `${name}='${value}'`;
    const escaped = value
      .replace(/\\/g, "\\\\")
      .replace(/"/g, '\\"')
      .replace(/\r/g, "\\r")
      .replace(/\n/g, "\\n");
    return `${name}="${escaped}"`;
  };
  const names = Object.keys(values).sort();
  return `${names.map((name) => line(name, values[name] ?? "")).join("\n")}\n`;
}

/** Hands the browser a file to save; the text never reaches the page. */
function saveFile(filename: string, text: string) {
  const url = URL.createObjectURL(new Blob([text], { type: "text/plain" }));
  const link = document.createElement("a");
  link.href = url;
  link.download = filename;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 0);
}

// ── environment picker ──────────────────────────────────────────────────────

function EnvironmentPicker(props: { value: string; onChange: (environment: string) => void }) {
  const [custom, setCustom] = createSignal("");
  const valid = () => ENVIRONMENT_NAME.test(custom());
  const tabs = () => {
    const list = ENVIRONMENTS.map((env) => ({
      value: env,
      label: env.charAt(0).toUpperCase() + env.slice(1),
    }));
    if (!ENVIRONMENTS.includes(props.value)) list.push({ value: props.value, label: props.value });
    return list;
  };
  return (
    <div class="mb-6 flex flex-wrap items-center justify-between gap-3">
      <Tabs segmented value={props.value} onChange={props.onChange} tabs={tabs()} />
      <form
        class="flex items-center gap-2"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid()) return;
          props.onChange(custom());
          setCustom("");
        }}
      >
        <Input
          class="h-8 w-48"
          aria-label="Custom environment"
          placeholder="Custom environment"
          maxLength={64}
          value={custom()}
          aria-invalid={custom() !== "" && !valid()}
          onInput={(e) => setCustom(e.currentTarget.value.toLowerCase())}
        />
        <Button type="submit" size="sm" variant="secondary" disabled={!valid()}>
          Open
        </Button>
      </form>
    </div>
  );
}

// ── the secrets of one scope + environment ──────────────────────────────────

function AddSecret(props: {
  project?: string;
  environment: string;
  backend: string;
  existing: string[];
  onSaved: () => void;
}) {
  const [name, setName] = createSignal("");
  const [value, setValue] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const nameError = () =>
    name() && !SECRET_NAME.test(name())
      ? "Use A-Z, 0-9 and _, and don't start with a digit."
      : null;
  const hint = () =>
    props.existing.includes(name()) ? "Replaces the current value." : "e.g. DATABASE_URL";

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    if (!SECRET_NAME.test(name()) || !value()) return;
    setBusy(true);
    try {
      await api.put("/v1/secrets", {
        project: props.project,
        environment: props.environment,
        name: name(),
        value: value(),
      });
      toast(`${name()} saved`, { description: `In ${props.environment}.`, tone: "success" });
      setName("");
      setValue("");
      props.onSaved();
    } catch (error) {
      fail("save secrets", error, props.backend);
    } finally {
      setBusy(false);
    }
  };

  return (
    <form class="grid gap-4 sm:grid-cols-[1fr_1fr_auto] sm:items-start" onSubmit={submit}>
      <Field label="Name" for="secret-name" hint={hint()} error={nameError()}>
        <Input
          id="secret-name"
          required
          maxLength={256}
          autocomplete="off"
          spellcheck={false}
          placeholder="API_KEY"
          value={name()}
          aria-invalid={nameError() !== null}
          onInput={(e) => setName(e.currentTarget.value.toUpperCase())}
        />
      </Field>
      <Field label="Value" for="secret-value" hint="Not shown again after saving.">
        <Input
          id="secret-value"
          type="password"
          required
          autocomplete="new-password"
          spellcheck={false}
          value={value()}
          onInput={(e) => setValue(e.currentTarget.value)}
        />
      </Field>
      <Button
        type="submit"
        class="sm:mt-6"
        loading={busy()}
        disabled={!SECRET_NAME.test(name()) || !value()}
      >
        <Plus class="h-4 w-4" /> Save
      </Button>
    </form>
  );
}

function SecretsTable(props: {
  project?: string;
  environment: string;
  listing: Listing;
  onChange: () => void;
}) {
  const [replacing, setReplacing] = createSignal<string | null>(null);
  const [replacement, setReplacement] = createSignal("");
  const [deleting, setDeleting] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);

  const replace = async () => {
    const name = replacing();
    if (!name || !replacement()) return;
    setBusy(true);
    try {
      await api.put("/v1/secrets", {
        project: props.project,
        environment: props.environment,
        name,
        value: replacement(),
      });
      toast(`${name} replaced`, { tone: "success" });
      setReplacing(null);
      props.onChange();
    } catch (error) {
      fail("save secrets", error, props.listing.backend);
    } finally {
      setReplacement("");
      setBusy(false);
    }
  };

  const remove = async () => {
    const name = deleting();
    if (!name) return;
    setBusy(true);
    try {
      await api.delete(
        `/v1/secrets?${query({ project: props.project, environment: props.environment, name })}`,
      );
      toast(`${name} deleted`);
      setDeleting(null);
      props.onChange();
    } catch (error) {
      fail("delete secrets", error, props.listing.backend);
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <Show
        when={props.listing.secrets.length > 0}
        fallback={
          <EmptyState
            class="py-8"
            icon={<KeyRound class="h-5 w-5" />}
            title={`No secrets in ${props.environment}`}
            description={
              can("secrets:write")
                ? "Add the first one above. Values are write-only from here on."
                : "Nothing is stored for this environment yet."
            }
          />
        }
      >
        <Table>
          <THead>
            <tr>
              <Th>Name</Th>
              <Th>Updated</Th>
              <Th>Readable</Th>
              <Th align="right">
                <span class="sr-only">Actions</span>
              </Th>
            </tr>
          </THead>
          <tbody>
            <For each={props.listing.secrets}>
              {(secret) => (
                <Tr>
                  <Td>
                    <code class="text-xs font-medium">{secret.name}</code>
                  </Td>
                  <Td class="text-muted-foreground">{formatDateTime(secret.updated_at)}</Td>
                  <Td>
                    <Show
                      when={secret.readable}
                      fallback={<Badge tone="warning">Write-only</Badge>}
                    >
                      <Badge>Readable</Badge>
                    </Show>
                  </Td>
                  <Td align="right">
                    <Show when={can("secrets:write")}>
                      <div class="flex justify-end gap-2">
                        <Button size="sm" variant="ghost" onClick={() => setReplacing(secret.name)}>
                          Replace
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => setDeleting(secret.name)}>
                          Delete
                        </Button>
                      </div>
                    </Show>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
      <Dialog
        open={replacing() !== null}
        onOpenChange={(open) => {
          if (!open) {
            setReplacing(null);
            setReplacement("");
          }
        }}
        title={`Replace ${replacing() ?? ""}`}
        description={`The new value takes effect in ${props.environment}. The old one is not shown.`}
        footer={
          <>
            <Button variant="secondary" onClick={() => setReplacing(null)}>
              Cancel
            </Button>
            <Button loading={busy()} disabled={!replacement()} onClick={() => void replace()}>
              Replace value
            </Button>
          </>
        }
      >
        <Input
          type="password"
          aria-label="New value"
          autocomplete="new-password"
          spellcheck={false}
          value={replacement()}
          onInput={(e) => setReplacement(e.currentTarget.value)}
        />
      </Dialog>
      <Dialog
        open={deleting() !== null}
        onOpenChange={(open) => !open && setDeleting(null)}
        title={`Delete ${deleting() ?? ""}?`}
        description={`Anything that reads it in ${props.environment} stops getting a value.`}
        footer={
          <>
            <Button variant="secondary" onClick={() => setDeleting(null)}>
              Cancel
            </Button>
            <Button variant="destructive" loading={busy()} onClick={() => void remove()}>
              Delete
            </Button>
          </>
        }
      />
    </>
  );
}

function BackendSection(props: {
  project?: string;
  environment: string;
  listing: Listing;
  onChange: () => void;
}) {
  const own = () => (props.project ? "project" : "team");
  const [exporting, setExporting] = createSignal(false);

  const exportEnv = async () => {
    setExporting(true);
    try {
      const values = await api.post<Record<string, string>>("/v1/secrets/export", {
        project: props.project,
        environment: props.environment,
      });
      const count = Object.keys(values).length;
      saveFile(`${props.project ?? "team"}.${props.environment}.env`, dotenv(values));
      toast(`Downloaded ${count} ${count === 1 ? "secret" : "secrets"}`, {
        description: "Saved as a .env file. Keep it out of version control.",
        tone: "success",
      });
    } catch (error) {
      fail("export secrets", error, props.listing.backend);
    } finally {
      setExporting(false);
    }
  };

  return (
    <Section
      title="Backend"
      description={
        props.project
          ? "Where this project's secrets are kept. Without its own choice it follows the team."
          : "Where team secrets are kept, and the default for every project."
      }
      actions={
        <Show when={can("secrets:manage")}>
          <Button
            size="sm"
            variant="secondary"
            loading={exporting()}
            disabled={!props.listing.readable || props.listing.secrets.length === 0}
            title={
              props.listing.readable
                ? `Download ${props.environment} as a .env file`
                : "This backend is write-only, so values can't be exported."
            }
            onClick={() => void exportEnv()}
          >
            <Download class="h-4 w-4" /> Download .env
          </Button>
        </Show>
      }
    >
      <div class="flex flex-wrap items-center gap-2 text-sm">
        <span>
          Stored in <strong>{backendLabel(props.listing.backend)}</strong>
        </span>
        <SourceBadge source={props.listing.source} />
        <Show when={!props.listing.readable}>
          <Badge tone="warning">Write-only</Badge>
        </Show>
      </div>
      <Show when={!props.listing.readable}>
        <p class="mt-2 text-xs text-muted-foreground">
          Values can be set and replaced here, but this backend never hands them back, so there is
          no export.
        </p>
      </Show>
      <Show when={props.project}>
        <p class="mt-2 text-xs text-muted-foreground">
          In the repository's config: {props.listing.git_backend ?? "not set"}
        </p>
      </Show>
      <Show when={can("secrets:manage")}>
        <BackendPicker
          project={props.project}
          selected={props.listing.source === own() ? props.listing.backend : ""}
          current={props.listing.backend}
          onChange={props.onChange}
        />
      </Show>
    </Section>
  );
}

/** Picks the backend for a scope; "" follows the team (or the installation) default. */
function BackendPicker(props: {
  project?: string;
  selected: string;
  current: string;
  onChange: () => void;
}) {
  const [backends] = createResource(() => api.get<Backend[]>("/v1/secrets/backends"));
  const [choice, setChoice] = createSignal("");
  const [saving, setSaving] = createSignal(false);

  createEffect(() => setChoice(props.selected));

  const select = async () => {
    setSaving(true);
    try {
      const result = await api.post<Selection>("/v1/secrets/selection", {
        project: props.project,
        backend: choice() || null,
      });
      toast(`Secrets now use ${backendLabel(result.backend)}`, {
        description: gitNote(result.git),
        tone: "success",
      });
      props.onChange();
    } catch (error) {
      fail("use this backend", error, choice() || props.current);
    } finally {
      setSaving(false);
    }
  };

  return (
    <>
      <div class="mt-4 flex max-w-xl flex-wrap items-end gap-3">
        <div class="min-w-56 flex-1">
          <Field label="Use" for="secrets-backend">
            <NativeSelect
              id="secrets-backend"
              value={choice()}
              onChange={(e) => setChoice(e.currentTarget.value)}
            >
              <option value="">
                {props.project ? "Follow the team default" : "Installation default"}
              </option>
              <For each={backends.error ? [] : backends()}>
                {(b) => (
                  <option value={b.id} disabled={!b.configured}>
                    {backendLabel(b.id)}
                    {b.configured ? "" : " (not configured)"}
                    {b.configured && b.readable === false ? " (write-only)" : ""}
                  </option>
                )}
              </For>
            </NativeSelect>
          </Field>
        </div>
        <Button variant="secondary" loading={saving()} onClick={() => void select()}>
          Save
        </Button>
      </div>
      <Show when={backends.error}>
        <p class="mt-2 text-xs text-destructive">
          Could not load the backends: {problemMessage(backends.error)}
        </p>
      </Show>
    </>
  );
}

function SecretsList(props: { project?: string; environment: string }) {
  const [listing, { refetch }] = useLiveQuery(
    () =>
      api.get<Listing>(
        `/v1/secrets?${query({ project: props.project, environment: props.environment })}`,
      ),
    topics,
  );
  /** The backend itself is the problem: say which way, and let a manager pick another. */
  const backendProblem = () => {
    const error = listing.error;
    return error instanceof ApiProblem &&
      (error.kind === "backend-token-unavailable" || error.kind === "backend-unsupported")
      ? error
      : null;
  };
  return (
    <Show
      when={!backendProblem()}
      fallback={
        <>
          <Show
            when={backendProblem()?.kind === "backend-token-unavailable"}
            fallback={
              <EmptyState
                icon={<KeyRound class="h-5 w-5" />}
                title="This backend can't list these secrets"
                description={problemMessage(backendProblem())}
              />
            }
          >
            <EmptyState
              icon={<KeyRound class="h-5 w-5" />}
              title="Connect GitHub to see these secrets"
              description="This scope keeps its secrets in GitHub, which Ever One reads as you."
              action={
                <A
                  href="/settings/registry"
                  class="inline-flex h-9 items-center rounded-md bg-action px-4 text-sm font-medium text-action-foreground hover:bg-action-hover"
                >
                  Connect in Git &amp; registry
                </A>
              }
            />
          </Show>
          <Show when={can("secrets:manage")}>
            <Section title="Backend" description="Or keep this scope's secrets somewhere else.">
              <BackendPicker project={props.project} selected="" current="" onChange={refetch} />
            </Section>
          </Show>
        </>
      }
    >
      <Loaded
        resource={listing}
        subject="secrets"
        onRetry={refetch}
        notFound={props.project ? PROJECT_NOT_FOUND : undefined}
      >
        {(l) => (
          <>
            <Show when={l().divergent}>
              <Alert tone="warning" class="mb-6" title="The repository disagrees">
                Its config names {backendLabel(l().git_backend)}, but Ever One uses{" "}
                {backendLabel(l().backend)}.{" "}
                {can("secrets:manage")
                  ? "Save a backend below to write one choice to both."
                  : "Ask a team admin to pick one backend."}
              </Alert>
            </Show>
            <Section
              title={`Secrets in ${props.environment}`}
              description="Names are listed; values never leave the backend for this page."
            >
              <Show when={can("secrets:write")}>
                <div class="mb-5">
                  <AddSecret
                    project={props.project}
                    environment={props.environment}
                    backend={l().backend}
                    existing={l().secrets.map((s) => s.name)}
                    onSaved={refetch}
                  />
                </div>
              </Show>
              <SecretsTable
                project={props.project}
                environment={props.environment}
                listing={l()}
                onChange={refetch}
              />
            </Section>
            <BackendSection
              project={props.project}
              environment={props.environment}
              listing={l()}
              onChange={refetch}
            />
          </>
        )}
      </Loaded>
    </Show>
  );
}

export function SecretsScreen(props: { project?: string }) {
  const [params, setParams] = useSearchParams();
  const environment = () =>
    typeof params.env === "string" && ENVIRONMENT_NAME.test(params.env) ? params.env : "production";
  return (
    <>
      <EnvironmentPicker value={environment()} onChange={(env) => setParams({ env })} />
      <SecretsList project={props.project} environment={environment()} />
    </>
  );
}
