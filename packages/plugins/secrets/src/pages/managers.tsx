import { api, can, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  ConfirmByName,
  CopyButton,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
  Table,
  Td,
  Textarea,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Plus from "lucide-solid/icons/plus";
import Vault from "lucide-solid/icons/vault";
import { createEffect, createResource, createSignal, createUniqueId, For, Show } from "solid-js";
import { labelProblem, managerConfig, managerMissing, managerOf, referenceTo } from "../model";
import { topics } from "../variables";

// ── /secrets/managers ───────────────────────────────────────────────────────

interface Assignment {
  project_id: string;
  environment_ids: string[];
}

interface Binding {
  id: string;
  backend: string;
  label: string;
  config: Record<string, unknown>;
  /** Whether a credential is stored (it is never shown). */
  credential: boolean;
  assignments: Assignment[];
  updated_at: string;
}

interface Listing {
  bindings: Binding[];
  /** The managers this installation can bind. */
  managers: string[];
}

interface Project {
  id: string;
  slug: string;
  name: string;
}

const q = encodeURIComponent;
const managerLabel = (id: string) => managerOf(id)?.label ?? id;

function failed(what: string, error: unknown) {
  toast(`Could not ${what}`, { description: problemMessage(error), tone: "danger" });
}

function BindDialog(props: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  managers: string[];
  projects: Project[];
  /** The binding being changed; none when binding a new one. */
  editing: Binding | null;
  onSaved: () => void;
}) {
  const id = createUniqueId();
  const [label, setLabel] = createSignal("");
  const [backend, setBackend] = createSignal("");
  const [values, setValues] = createSignal<Record<string, string>>({});
  const [credential, setCredential] = createSignal("");
  const [assigned, setAssigned] = createSignal<string[]>([]);
  const [busy, setBusy] = createSignal(false);

  createEffect(() => {
    if (!props.open) return;
    const b = props.editing;
    setLabel(b?.label ?? "");
    setBackend(b?.backend ?? props.managers[0] ?? "");
    setValues(Object.fromEntries(Object.entries(b?.config ?? {}).map(([k, v]) => [k, String(v)])));
    setCredential("");
    setAssigned(b?.assignments.map((a) => a.project_id) ?? []);
  });

  const manager = () => managerOf(backend());
  const problem = () => labelProblem(label());
  const missing = () => managerMissing(backend(), values());
  const ready = () =>
    label() !== "" &&
    problem() === null &&
    backend() !== "" &&
    missing().length === 0 &&
    // A new binding needs its credential; an existing one keeps it.
    (props.editing !== null || credential() !== "");

  const save = async (event: SubmitEvent) => {
    event.preventDefault();
    if (!ready() || busy()) return;
    setBusy(true);
    try {
      const before = new Map(props.editing?.assignments.map((a) => [a.project_id, a]) ?? []);
      const body: Record<string, unknown> = {
        label: label(),
        config: managerConfig(backend(), values()),
        // A project that was narrowed to some environments stays narrowed.
        assignments: assigned().flatMap((projectId) => {
          const project = props.projects.find((p) => p.id === projectId);
          return project
            ? [
                {
                  project: project.slug,
                  environments: before.get(projectId)?.environment_ids ?? [],
                },
              ]
            : [];
        }),
      };
      if (!props.editing) body.backend = backend();
      if (credential() !== "") body.credential = credential();
      await api.post("/v1/secrets/bindings", body);
      toast(`${label()} ${props.editing ? "saved" : "bound"}`, { tone: "success" });
      props.onOpenChange(false);
      props.onSaved();
    } catch (error) {
      failed("save the binding", error);
    } finally {
      setCredential("");
      setBusy(false);
    }
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      title={props.editing ? `Change ${props.editing.label}` : "Bind a secret manager"}
      description="Values stay in your secret manager: a variable names a key, and the value is read when a release is delivered."
    >
      <form class="space-y-4" onSubmit={save}>
        <div class="grid gap-4 sm:grid-cols-2">
          <Field
            label="Label"
            for={`${id}-label`}
            error={problem()}
            hint={`Written in references: \${{ ext:<label>/… }}`}
          >
            <Input
              id={`${id}-label`}
              required
              maxLength={64}
              autocomplete="off"
              spellcheck={false}
              disabled={props.editing !== null}
              value={label()}
              aria-invalid={problem() !== null}
              onInput={(event) => setLabel(event.currentTarget.value)}
            />
          </Field>
          <Field label="Secret manager" for={`${id}-backend`}>
            <NativeSelect
              id={`${id}-backend`}
              disabled={props.editing !== null}
              value={backend()}
              onChange={(event) => {
                setBackend(event.currentTarget.value);
                setValues({});
              }}
            >
              <For each={props.managers}>{(m) => <option value={m}>{managerLabel(m)}</option>}</For>
            </NativeSelect>
          </Field>
        </div>
        <For each={manager()?.fields ?? []}>
          {(field) => (
            <Field
              label={field.optional ? `${field.label} (optional)` : field.label}
              for={`${id}-${field.name}`}
            >
              <Input
                id={`${id}-${field.name}`}
                autocomplete="off"
                spellcheck={false}
                placeholder={field.placeholder}
                value={values()[field.name] ?? ""}
                onInput={(event) =>
                  setValues((all) => ({ ...all, [field.name]: event.currentTarget.value }))
                }
              />
            </Field>
          )}
        </For>
        <Field
          label={manager()?.credential.label ?? "Credential"}
          for={`${id}-credential`}
          hint={
            props.editing?.credential
              ? "Leave empty to keep the stored one. It is never shown again."
              : `${manager()?.credential.hint ?? ""} It is never shown again.`
          }
        >
          <Show
            when={manager()?.credential.multiline}
            fallback={
              <Input
                id={`${id}-credential`}
                type="password"
                autocomplete="new-password"
                spellcheck={false}
                value={credential()}
                onInput={(event) => setCredential(event.currentTarget.value)}
              />
            }
          >
            <Textarea
              id={`${id}-credential`}
              rows={4}
              class="font-mono text-xs"
              autocomplete="off"
              spellcheck={false}
              value={credential()}
              onInput={(event) => setCredential(event.currentTarget.value)}
            />
          </Show>
        </Field>
        <fieldset>
          <legend class="text-sm font-medium">Projects that may read through it</legend>
          <p class="mb-2 text-xs text-muted-foreground">
            A resource of any other project is refused. Narrow a project to some of its environments
            with <code>ever-one secrets bind --assign project=env_…</code>.
          </p>
          <Show
            when={props.projects.length > 0}
            fallback={<p class="text-sm text-muted-foreground">There are no projects yet.</p>}
          >
            <div class="grid gap-1 sm:grid-cols-2">
              <For each={props.projects}>
                {(project) => (
                  <label class="flex items-center gap-2 text-sm">
                    <input
                      type="checkbox"
                      checked={assigned().includes(project.id)}
                      onChange={(event) =>
                        setAssigned((ids) =>
                          event.currentTarget.checked
                            ? [...ids, project.id]
                            : ids.filter((x) => x !== project.id),
                        )
                      }
                    />
                    {project.name}
                  </label>
                )}
              </For>
            </div>
          </Show>
        </fieldset>
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onOpenChange(false)}>
            Cancel
          </Button>
          <Button type="submit" disabled={!ready()} loading={busy()}>
            {props.editing ? "Save" : "Bind"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/** The key names at a path of a bound manager: names only, each with the reference that reads it. */
function KeysDialog(props: { binding: Binding | null; onClose: () => void }) {
  const id = createUniqueId();
  const [path, setPath] = createSignal("");
  const [keys, setKeys] = createSignal<string[] | null>(null);
  const [busy, setBusy] = createSignal(false);

  createEffect(() => {
    if (props.binding) {
      setPath("");
      setKeys(null);
    }
  });

  const look = async (event: SubmitEvent) => {
    event.preventDefault();
    const binding = props.binding;
    if (!binding || path() === "" || busy()) return;
    setBusy(true);
    try {
      const result = await api.get<{ keys: string[] }>(
        `/v1/secrets/bindings/${q(binding.label)}/keys?path=${q(path())}`,
      );
      setKeys(result.keys);
    } catch (error) {
      setKeys(null);
      failed("list the keys", error);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open={props.binding !== null}
      onOpenChange={(open) => !open && props.onClose()}
      title={`Keys in ${props.binding?.label ?? ""}`}
      description="Names only: a value is never read into the console."
    >
      <form class="flex items-end gap-3" onSubmit={look}>
        <div class="flex-1">
          <Field
            label="Path"
            for={`${id}-path`}
            hint={
              managerOf(props.binding?.backend ?? "")?.path ?? "The path in the secret manager."
            }
          >
            <Input
              id={`${id}-path`}
              autocomplete="off"
              spellcheck={false}
              maxLength={512}
              value={path()}
              onInput={(event) => setPath(event.currentTarget.value)}
            />
          </Field>
        </div>
        <Button type="submit" variant="secondary" disabled={path() === ""} loading={busy()}>
          List keys
        </Button>
      </form>
      <Show when={keys()}>
        {(found) => (
          <Show
            when={found().length > 0}
            fallback={
              <p class="mt-4 text-sm text-muted-foreground" role="status">
                Nothing is stored at that path.
              </p>
            }
          >
            <ul class="mt-4 space-y-1" aria-label="Keys">
              <For each={found()}>
                {(key) => (
                  <li class="flex items-center justify-between gap-3">
                    <code class="break-all text-xs">
                      {referenceTo(props.binding?.label ?? "", path(), key)}
                    </code>
                    <CopyButton
                      value={referenceTo(props.binding?.label ?? "", path(), key)}
                      label={`the reference to ${key}`}
                    />
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Show>
    </Dialog>
  );
}

export default function SecretManagers() {
  const [listing, { refetch }] = useLiveQuery(
    () => api.get<Listing>("/v1/secrets/bindings"),
    topics,
  );
  const [projects] = createResource(() =>
    api.get<{ projects: Project[] }>("/v1/projects").then(
      (listing) => listing.projects,
      () => [] as Project[],
    ),
  );
  const [binding, setBinding] = createSignal(false);
  const [editing, setEditing] = createSignal<Binding | null>(null);
  const [browsing, setBrowsing] = createSignal<Binding | null>(null);
  const [unbinding, setUnbinding] = createSignal<Binding | null>(null);
  const projectList = () => projects() ?? [];
  const projectName = (id: string) => projectList().find((p) => p.id === id)?.name ?? id;

  const unbind = async (b: Binding) => {
    try {
      await api.delete(`/v1/secrets/bindings/${q(b.label)}`);
      toast(`${b.label} unbound`, { description: "Its credential was removed." });
      refetch();
    } catch (error) {
      failed("unbind the secret manager", error);
      return false;
    }
  };

  return (
    <>
      <PageHeader
        local="ever-one secrets bindings"
        title="Secret managers"
        description="Secret managers you run, bound to the workspace. A variable names a key there; the value is read only when a release is delivered, and never copied here."
        icon={<Vault class="h-4 w-4" />}
      />
      <Section
        title="Bound to this workspace"
        description="Each can be read by the projects it is assigned to, through references that start with its label."
        actions={
          <Show when={can("secrets:manage")}>
            <Button size="sm" onClick={() => setBinding(true)}>
              <Plus class="h-4 w-4" /> Bind a secret manager
            </Button>
          </Show>
        }
      >
        <Loaded resource={listing} subject="the secret managers" onRetry={refetch}>
          {(l) => (
            <Show
              when={l().bindings.length > 0}
              fallback={
                <EmptyState
                  class="py-8"
                  icon={<Vault class="h-5 w-5" />}
                  title="No secret manager is bound"
                  description={
                    can("secrets:manage")
                      ? "Bind one to keep values where they already live and refer to them from variables."
                      : "Someone who manages secrets can bind one."
                  }
                />
              }
            >
              <Table>
                <THead>
                  <tr>
                    <Th>Label</Th>
                    <Th>Secret manager</Th>
                    <Th>Credential</Th>
                    <Th>Projects</Th>
                    <Th>Changed</Th>
                    <Th align="right">
                      <span class="sr-only">Actions</span>
                    </Th>
                  </tr>
                </THead>
                <tbody>
                  <For each={l().bindings}>
                    {(b) => (
                      <Tr>
                        <Td>
                          <code class="text-xs font-medium">{b.label}</code>
                        </Td>
                        <Td>{managerLabel(b.backend)}</Td>
                        <Td>
                          <Show when={b.credential} fallback={<Badge tone="warning">None</Badge>}>
                            <Badge>Stored</Badge>
                          </Show>
                        </Td>
                        <Td class="text-muted-foreground">
                          {b.assignments.length > 0
                            ? b.assignments.map((a) => projectName(a.project_id)).join(", ")
                            : "None yet"}
                        </Td>
                        <Td class="text-muted-foreground">{formatDateTime(b.updated_at)}</Td>
                        <Td align="right">
                          <div class="flex justify-end gap-2">
                            <Button size="sm" variant="ghost" onClick={() => setBrowsing(b)}>
                              Keys
                            </Button>
                            <Show when={can("secrets:manage")}>
                              <Button size="sm" variant="ghost" onClick={() => setEditing(b)}>
                                Change
                              </Button>
                              <Button size="sm" variant="ghost" onClick={() => setUnbinding(b)}>
                                Unbind
                              </Button>
                            </Show>
                          </div>
                        </Td>
                      </Tr>
                    )}
                  </For>
                </tbody>
              </Table>
            </Show>
          )}
        </Loaded>
      </Section>
      <BindDialog
        open={binding() || editing() !== null}
        onOpenChange={(open) => {
          if (!open) {
            setBinding(false);
            setEditing(null);
          }
        }}
        managers={listing.error ? [] : (listing()?.managers ?? [])}
        projects={projectList()}
        editing={editing()}
        onSaved={refetch}
      />
      <KeysDialog binding={browsing()} onClose={() => setBrowsing(null)} />
      <ConfirmByName
        open={unbinding() !== null}
        onOpenChange={(open) => !open && setUnbinding(null)}
        title={`Unbind ${unbinding()?.label ?? ""}?`}
        name={unbinding()?.label ?? ""}
        confirmLabel="Unbind"
        onConfirm={() => {
          const b = unbinding();
          return b ? unbind(b) : undefined;
        }}
      >
        Its credential is removed. Variables that read keys through it stop resolving, so a release
        that needs one is refused until it is bound again under the same label.
      </ConfirmByName>
    </>
  );
}
