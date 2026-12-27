import { ApiProblem, api, can, me, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  ConfirmByName,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  Section,
  StatusChip,
  type StatusTone,
  Switch,
  Table,
  Td,
  Textarea,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Download from "lucide-solid/icons/download";
import FileText from "lucide-solid/icons/file-text";
import Plus from "lucide-solid/icons/plus";
import Variable from "lucide-solid/icons/variable";
import { createEffect, createSignal, createUniqueId, For, type JSX, Show } from "solid-js";
import {
  accept,
  canApply,
  driftNames,
  editorSkips,
  editorText,
  type ImportReport,
  importSummary,
  kindView,
  nameProblem,
  nextActive,
  type Place,
  placeQuery,
  type SuggestContext,
  type Suggestion,
  shownValue,
  suggest,
  type Variable as Var,
} from "./model";

/** The workspace's `secrets` topic: variables, bindings and configuration changes arrive on it. */
export const topics = () => (me() ? [`secrets:${me()?.workspace.id}`] : []);

const q = encodeURIComponent;

function failed(what: string, error: unknown) {
  toast(`Could not ${what}`, { description: problemMessage(error), tone: "danger" });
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

// ── a value with `${{ }}` completion ────────────────────────────────────────

/**
 * A text area that offers what a `${{ }}` reference can name while one is being typed. Arrow
 * keys move through the list, Enter or Tab takes the choice, Escape closes the list; the text
 * area keeps the focus throughout, and the list is announced through `aria-activedescendant`.
 */
export function ReferenceArea(props: {
  id: string;
  value: string;
  onChange: (value: string) => void;
  context: SuggestContext;
  rows?: number;
  placeholder?: string;
  describedBy?: string;
}) {
  const listId = createUniqueId();
  const [options, setOptions] = createSignal<Suggestion[]>([]);
  const [active, setActive] = createSignal(0);
  let area: HTMLTextAreaElement | undefined;

  const refresh = () => {
    if (!area) return;
    setOptions(suggest(area.value, area.selectionStart ?? area.value.length, props.context));
    setActive(0);
  };
  const take = (suggestion: Suggestion) => {
    if (!area) return;
    const next = accept(area.value, area.selectionStart ?? area.value.length, suggestion);
    props.onChange(next.text);
    area.value = next.text;
    area.setSelectionRange(next.cursor, next.cursor);
    area.focus();
    refresh();
  };
  const onKeyDown: JSX.EventHandler<HTMLTextAreaElement, KeyboardEvent> = (event) => {
    const list = options();
    if (list.length === 0) return;
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      setOptions([]);
      return;
    }
    if (event.key === "Enter" || event.key === "Tab") {
      const chosen = list[active()];
      if (chosen) {
        event.preventDefault();
        take(chosen);
      }
      return;
    }
    const moved = nextActive(event.key, active(), list.length);
    if (moved !== null) {
      event.preventDefault();
      setActive(moved);
    }
  };

  return (
    <div class="relative">
      <Textarea
        ref={area}
        id={props.id}
        rows={props.rows ?? 3}
        class="font-mono text-xs"
        spellcheck={false}
        autocomplete="off"
        placeholder={props.placeholder}
        value={props.value}
        role="combobox"
        aria-autocomplete="list"
        aria-expanded={options().length > 0}
        aria-controls={listId}
        aria-describedby={props.describedBy}
        aria-activedescendant={options().length > 0 ? `${listId}-${active()}` : undefined}
        onInput={(event) => {
          props.onChange(event.currentTarget.value);
          refresh();
        }}
        onClick={refresh}
        onKeyUp={(event) => {
          if (event.key.startsWith("Arrow") && options().length === 0) refresh();
        }}
        onKeyDown={onKeyDown}
        onBlur={() => setOptions([])}
      />
      <div
        id={listId}
        role="listbox"
        aria-label="References"
        class="absolute left-0 right-0 z-10 mt-1 max-h-56 overflow-auto rounded-md border border-border bg-surface shadow-lg"
        classList={{ hidden: options().length === 0 }}
      >
        <For each={options()}>
          {(option, index) => (
            <div
              id={`${listId}-${index()}`}
              role="option"
              tabIndex={-1}
              aria-selected={index() === active()}
              class="flex cursor-pointer items-baseline justify-between gap-3 px-3 py-1.5 text-xs"
              classList={{ "bg-surface-secondary": index() === active() }}
              // The text area must keep the focus: take the choice before the blur.
              onMouseDown={(event) => {
                event.preventDefault();
                take(option);
              }}
            >
              <code class="font-medium">{option.label}</code>
              <span class="text-muted-foreground">{option.detail}</span>
            </div>
          )}
        </For>
      </div>
    </div>
  );
}

// ── one variable: add or change ─────────────────────────────────────────────

const GENERATORS = [
  { value: "password", label: "Password (32 characters)" },
  { value: "hex", label: "Random hex (32 bytes)" },
  { value: "base64", label: "Random base64 (32 bytes)" },
  { value: "uuid", label: "UUID" },
  { value: "keypair", label: "Key pair (Ed25519; the public key in NAME_PUBLIC)" },
];

function VariableDialog(props: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  place: Place;
  /** The variable being changed; none when adding. */
  editing: Var | null;
  shared: boolean;
  context: SuggestContext;
  onSaved: () => void;
}) {
  const id = createUniqueId();
  const [name, setName] = createSignal("");
  const [kind, setKind] = createSignal("plain");
  const [value, setValue] = createSignal("");
  const [generator, setGenerator] = createSignal("password");
  const [phase, setPhase] = createSignal("runtime");
  const [required, setRequired] = createSignal(false);
  const [inherit, setInherit] = createSignal(false);
  const [onlyIn, setOnlyIn] = createSignal("");
  const [description, setDescription] = createSignal("");
  const [busy, setBusy] = createSignal(false);

  // Each opening starts from the variable (or empty): nothing typed for the last one stays.
  createEffect(() => {
    if (!props.open) return;
    const v = props.editing;
    setName(v?.name ?? "");
    setKind(v ? (v.kind === "reference" ? "plain" : v.kind) : "plain");
    setValue(v && !v.secret ? (v.value ?? "") : "");
    setGenerator("password");
    setPhase(v?.phase ?? "runtime");
    setRequired(v?.required ?? false);
    setInherit(v?.inherit ?? false);
    setOnlyIn(v?.environment_name ?? "");
    setDescription(v?.description ?? "");
  });

  const editing = () => props.editing !== null;
  const takesValue = () => kind() === "plain" || kind() === "secret";
  const problem = () => nameProblem(name());
  const ready = () =>
    name() !== "" &&
    problem() === null &&
    // A new plain or secret variable needs its value; an existing one may keep it.
    (editing() || !takesValue() || value() !== "");

  const save = async (event: SubmitEvent) => {
    event.preventDefault();
    if (!ready() || busy()) return;
    setBusy(true);
    try {
      const body: Record<string, unknown> = {
        ...props.place,
        name: name(),
        phase: phase(),
        required: required(),
        description: description(),
      };
      if (props.shared) {
        body.inherit = inherit();
        if (onlyIn() !== "") body.environment_name = onlyIn();
      }
      if (!editing() && kind() === "generated") body.generator = { type: generator() };
      if (takesValue() && value() !== "") {
        body.value = value();
        if (kind() === "secret") body.kind = "secret";
      }
      const result = await api.post<{ created: boolean; warnings?: string[] }>(
        "/v1/secrets/variables",
        body,
      );
      toast(`${name()} ${result.created ? "added" : "saved"}`, {
        description: result.warnings?.join(" "),
        tone: result.warnings?.length ? "info" : "success",
      });
      props.onOpenChange(false);
      props.onSaved();
    } catch (error) {
      failed("save the variable", error);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      title={editing() ? `Change ${props.editing?.name}` : "Add a variable"}
      description={
        editing() && props.editing?.secret
          ? "Leave the value empty to keep the secret as it is."
          : undefined
      }
    >
      <form class="space-y-4" onSubmit={save}>
        <Field label="Name" for={`${id}-name`} error={problem()} hint="e.g. DATABASE_URL">
          <Input
            id={`${id}-name`}
            required
            maxLength={128}
            autocomplete="off"
            spellcheck={false}
            disabled={editing()}
            value={name()}
            aria-invalid={problem() !== null}
            onInput={(event) => setName(event.currentTarget.value)}
          />
        </Field>
        <Show when={!editing()}>
          <Field label="Kind" for={`${id}-kind`}>
            <NativeSelect
              id={`${id}-kind`}
              value={kind()}
              onChange={(event) => setKind(event.currentTarget.value)}
            >
              <option value="plain">Plain: readable; may hold {`\${{ }}`} references</option>
              <option value="secret">Secret: write-only, never shown again</option>
              <option value="generated">Generated: a secret the platform makes once</option>
            </NativeSelect>
          </Field>
        </Show>
        <Show when={kind() === "plain"}>
          <Field
            label="Value"
            for={`${id}-value`}
            hint={`Type \${{ to refer to another variable, a resource's output or a secret manager's key.`}
          >
            <ReferenceArea
              id={`${id}-value`}
              value={value()}
              onChange={setValue}
              context={props.context}
            />
          </Field>
        </Show>
        <Show when={kind() === "secret"}>
          <Field label="Value" for={`${id}-secret`} hint="Not shown again after saving.">
            <Input
              id={`${id}-secret`}
              type="password"
              autocomplete="new-password"
              spellcheck={false}
              value={value()}
              onInput={(event) => setValue(event.currentTarget.value)}
            />
          </Field>
        </Show>
        <Show when={kind() === "generated" && !editing()}>
          <Field
            label="Made as"
            for={`${id}-generator`}
            hint="Made once; rotate it to make it anew."
          >
            <NativeSelect
              id={`${id}-generator`}
              value={generator()}
              onChange={(event) => setGenerator(event.currentTarget.value)}
            >
              <For each={GENERATORS}>{(g) => <option value={g.value}>{g.label}</option>}</For>
            </NativeSelect>
          </Field>
        </Show>
        <div class="grid gap-4 sm:grid-cols-2">
          <Field label="Used at" for={`${id}-phase`}>
            <NativeSelect
              id={`${id}-phase`}
              value={phase()}
              onChange={(event) => setPhase(event.currentTarget.value)}
            >
              <option value="runtime">Run time</option>
              <option value="build">Build time</option>
              <option value="both">Both</option>
            </NativeSelect>
          </Field>
          <Show when={props.shared}>
            <Field label="Only in environment" for={`${id}-only`} hint="Empty: every environment.">
              <Input
                id={`${id}-only`}
                placeholder="production"
                maxLength={64}
                disabled={editing()}
                value={onlyIn()}
                onInput={(event) => setOnlyIn(event.currentTarget.value.toLowerCase())}
              />
            </Field>
          </Show>
        </div>
        <Field label="Description" for={`${id}-description`}>
          <Input
            id={`${id}-description`}
            maxLength={500}
            value={description()}
            onInput={(event) => setDescription(event.currentTarget.value)}
          />
        </Field>
        <div class="flex flex-wrap gap-6">
          <Switch
            checked={required()}
            onChange={setRequired}
            label="Required: a release is refused while it has no value"
          />
          <Show when={props.shared}>
            <Switch
              checked={inherit()}
              onChange={setInherit}
              label="Every resource receives it without referring to it"
            />
          </Show>
        </div>
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onOpenChange(false)}>
            Cancel
          </Button>
          <Button type="submit" disabled={!ready()} loading={busy()}>
            Save
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

// ── the place as `.env` text ────────────────────────────────────────────────

const ACTION: Record<string, { label: string; tone: StatusTone }> = {
  create: { label: "New", tone: "success" },
  update: { label: "Changed", tone: "info" },
  unchanged: { label: "Unchanged", tone: "neutral" },
  conflict: { label: "Conflict", tone: "danger" },
  skip: { label: "Left as it is", tone: "neutral" },
  failed: { label: "Failed", tone: "danger" },
};

function EnvEditor(props: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  place: Place;
  variables: Var[];
  context: SuggestContext;
  onSaved: () => void;
}) {
  const id = createUniqueId();
  const [text, setText] = createSignal("");
  const [asSecret, setAsSecret] = createSignal<string[]>([]);
  const [left, setLeft] = createSignal<string[]>([]);
  const [report, setReport] = createSignal<ImportReport | null>(null);
  const [busy, setBusy] = createSignal(false);

  createEffect(() => {
    if (!props.open) return;
    setText(editorText(props.variables));
    setAsSecret([]);
    setLeft([]);
    setReport(null);
  });

  const send = async (apply: boolean) => {
    setBusy(true);
    try {
      const result = await api.post<ImportReport>(
        `/v1/secrets/variables:import?${placeQuery(props.place)}`,
        {
          text: text(),
          apply,
          secret: asSecret(),
          // A secret's line left at `<set>` keeps the secret as it is.
          skip: [...new Set([...editorSkips(text()), ...left()])],
        },
      );
      setReport(result);
      if (result.applied) {
        const failures = result.summary.failed ?? 0;
        toast(failures > 0 ? "Some variables were not saved" : "Variables saved", {
          description: importSummary(result),
          tone: failures > 0 ? "danger" : "success",
        });
        props.onSaved();
        if (failures === 0) props.onOpenChange(false);
      }
    } catch (error) {
      // A conflict found between the preview and the apply: show the preview again.
      if (apply && error instanceof ApiProblem && error.status === 409) {
        toast("Something changed meanwhile", {
          description: "Look at the preview again.",
          tone: "info",
        });
        await send(false);
      } else {
        failed(apply ? "save the variables" : "read the text", error);
      }
    } finally {
      setBusy(false);
    }
  };

  const decide = (name: string, how: "secret" | "skip") => {
    if (how === "secret") setAsSecret((names) => [...new Set([...names, name])]);
    else setLeft((names) => [...new Set([...names, name])]);
    void send(false);
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      title="Edit as .env"
      description="One KEY=value a line. A secret shows as <set>: leave the line and the secret stays as it is. Removing a line removes nothing."
      class="max-w-3xl"
    >
      <div class="space-y-4">
        <Field label="Variables" for={`${id}-text`} hint={`Type \${{ for a reference.`}>
          <ReferenceArea
            id={`${id}-text`}
            rows={12}
            value={text()}
            onChange={(next) => {
              setText(next);
              setReport(null);
            }}
            context={props.context}
          />
        </Field>
        <Show when={report()}>
          {(r) => (
            <section aria-label="What would change" class="space-y-3">
              <p class="text-sm font-medium" role="status">
                {r().applied ? "Saved" : "Preview"}: {importSummary(r())}
              </p>
              <Show when={(r().errors ?? []).length > 0}>
                <Alert tone="danger" title="Some lines could not be read">
                  <ul class="list-inside list-disc">
                    <For each={r().errors}>
                      {(e) => (
                        <li>
                          Line {e.line}: {e.message}
                        </li>
                      )}
                    </For>
                  </ul>
                </Alert>
              </Show>
              <Table>
                <THead>
                  <tr>
                    <Th>Name</Th>
                    <Th>What happens</Th>
                    <Th>Kind</Th>
                    <Th>
                      <span class="sr-only">Decide</span>
                    </Th>
                  </tr>
                </THead>
                <tbody>
                  <For each={r().entries.filter((e) => e.action !== "unchanged")}>
                    {(entry) => (
                      <Tr>
                        <Td>
                          <code class="text-xs font-medium">{entry.name}</code>
                          <Show when={entry.reason}>
                            <p class="text-xs text-muted-foreground">{entry.reason}</p>
                          </Show>
                        </Td>
                        <Td>
                          <StatusChip
                            tone={ACTION[entry.action]?.tone ?? "neutral"}
                            label={ACTION[entry.action]?.label ?? entry.action}
                          />
                        </Td>
                        <Td>{kindView(entry.kind ?? "").label}</Td>
                        <Td align="right">
                          <Show when={entry.action === "conflict"}>
                            <div class="flex justify-end gap-2">
                              <Button
                                size="sm"
                                variant="secondary"
                                onClick={() => decide(entry.name, "secret")}
                              >
                                Make it a secret
                              </Button>
                              <Button
                                size="sm"
                                variant="ghost"
                                onClick={() => decide(entry.name, "skip")}
                              >
                                Leave it out
                              </Button>
                            </div>
                          </Show>
                        </Td>
                      </Tr>
                    )}
                  </For>
                </tbody>
              </Table>
            </section>
          )}
        </Show>
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onOpenChange(false)}>
            Close
          </Button>
          <Button variant="secondary" loading={busy()} onClick={() => void send(false)}>
            Preview changes
          </Button>
          <Button
            disabled={!(report() && !report()?.applied && canApply(report() as ImportReport))}
            loading={busy()}
            onClick={() => void send(true)}
          >
            Save
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

// ── the variables of one place ──────────────────────────────────────────────

export function VariablesOf(props: {
  place: Place;
  title: string;
  description: string;
  /** Workspace and project variables can be inherited and narrowed to an environment. */
  shared?: boolean;
  context?: SuggestContext;
  /** Told the names of this place's variables (for references elsewhere on the page). */
  onNames?: (names: string[]) => void;
}) {
  const [list, { refetch }] = useLiveQuery(
    () => api.get<Var[]>(`/v1/secrets/variables?${placeQuery(props.place)}`),
    topics,
  );
  const [adding, setAdding] = createSignal(false);
  const [editing, setEditing] = createSignal<Var | null>(null);
  const [asText, setAsText] = createSignal(false);
  const [deleting, setDeleting] = createSignal<Var | null>(null);
  const [rotating, setRotating] = createSignal<Var | null>(null);
  const variables = () => (list.error ? [] : (list() ?? []));
  const context = () => props.context ?? {};

  createEffect(() => props.onNames?.(variables().map((v) => v.name)));

  const remove = async (v: Var) => {
    try {
      await api.delete(`/v1/secrets/variables/${q(v.id)}`);
      toast(`${v.name} removed`);
      refetch();
    } catch (error) {
      failed("remove the variable", error);
      return false;
    }
  };
  const rotate = async (v: Var) => {
    try {
      await api.post(`/v1/secrets/variables/${q(v.id)}:rotate`, { confirm: v.name });
      toast(`${v.name} made anew`, {
        description: "Resources that use it show a configuration change until they are deployed.",
        tone: "success",
      });
      refetch();
    } catch (error) {
      failed("rotate the value", error);
      return false;
    }
  };

  return (
    <Section
      title={props.title}
      description={props.description}
      actions={
        <Show when={can("secrets:write")}>
          <div class="flex gap-2">
            <Button size="sm" variant="secondary" onClick={() => setAsText(true)}>
              <FileText class="h-4 w-4" /> Edit as .env
            </Button>
            <Button size="sm" onClick={() => setAdding(true)}>
              <Plus class="h-4 w-4" /> Add variable
            </Button>
          </div>
        </Show>
      }
    >
      <Loaded resource={list} subject="the variables" onRetry={refetch}>
        {(rows) => (
          <Show
            when={rows().length > 0}
            fallback={
              <EmptyState
                class="py-8"
                icon={<Variable class="h-5 w-5" />}
                title="No variables here yet"
                description={
                  can("secrets:write")
                    ? "Add one, or paste a .env with Edit as .env."
                    : "Nothing is set here."
                }
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>Name</Th>
                  <Th>Kind</Th>
                  <Th>Value</Th>
                  <Th>Used at</Th>
                  <Th>Changed</Th>
                  <Th align="right">
                    <span class="sr-only">Actions</span>
                  </Th>
                </tr>
              </THead>
              <tbody>
                <For each={rows()}>
                  {(v) => (
                    <Tr>
                      <Td>
                        <code class="text-xs font-medium">{v.name}</code>
                        <Show when={v.environment_name}>
                          <Badge class="ml-2">{v.environment_name}</Badge>
                        </Show>
                        <Show when={v.required}>
                          <Badge class="ml-2" tone="info">
                            Required
                          </Badge>
                        </Show>
                        <Show when={v.description}>
                          <p class="text-xs text-muted-foreground">{v.description}</p>
                        </Show>
                      </Td>
                      <Td>
                        <StatusChip tone={kindView(v.kind).tone} label={kindView(v.kind).label} />
                        <Show when={v.looks_secret}>
                          <Badge class="ml-2" tone="warning">
                            Looks like a secret
                          </Badge>
                        </Show>
                      </Td>
                      <Td>
                        <code class="break-all text-xs">{shownValue(v)}</code>
                      </Td>
                      <Td class="text-muted-foreground">{v.phase}</Td>
                      <Td class="text-muted-foreground">{formatDateTime(v.updated_at)}</Td>
                      <Td align="right">
                        <Show when={can("secrets:write")}>
                          <div class="flex justify-end gap-2">
                            <Show when={v.kind === "generated" && !v.generator?.of}>
                              <Button size="sm" variant="ghost" onClick={() => setRotating(v)}>
                                Rotate
                              </Button>
                            </Show>
                            <Show
                              when={
                                v.kind === "plain" || v.kind === "reference" || v.kind === "secret"
                              }
                            >
                              <Button size="sm" variant="ghost" onClick={() => setEditing(v)}>
                                Change
                              </Button>
                            </Show>
                            <Button size="sm" variant="ghost" onClick={() => setDeleting(v)}>
                              Remove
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
        )}
      </Loaded>
      <VariableDialog
        open={adding() || editing() !== null}
        onOpenChange={(open) => {
          if (!open) {
            setAdding(false);
            setEditing(null);
          }
        }}
        place={props.place}
        editing={editing()}
        shared={props.shared ?? false}
        context={context()}
        onSaved={refetch}
      />
      <EnvEditor
        open={asText()}
        onOpenChange={setAsText}
        place={props.place}
        variables={variables()}
        context={context()}
        onSaved={refetch}
      />
      <ConfirmByName
        open={deleting() !== null}
        onOpenChange={(open) => !open && setDeleting(null)}
        title={`Remove ${deleting()?.name ?? ""}?`}
        name={deleting()?.name ?? ""}
        confirmLabel="Remove"
        onConfirm={() => {
          const v = deleting();
          return v ? remove(v) : undefined;
        }}
      >
        Resources that use it show a configuration change, and a release that needs it is refused.
        Releases already made keep working: a secret's value is kept for 30 days.
      </ConfirmByName>
      <ConfirmByName
        open={rotating() !== null}
        onOpenChange={(open) => !open && setRotating(null)}
        title={`Rotate ${rotating()?.name ?? ""}?`}
        name={rotating()?.name ?? ""}
        confirmLabel="Rotate"
        onConfirm={() => {
          const v = rotating();
          return v ? rotate(v) : undefined;
        }}
      >
        A new value is made, and its public key or password with it. Running releases keep the old
        value until they are deployed again.
      </ConfirmByName>
    </Section>
  );
}

// ── what a resource receives ────────────────────────────────────────────────

interface Resolved {
  config_hash: string;
  env: { name: string; value: string; secret: boolean; source: { scope: string } }[];
  files?: { name: string; mount_path: string; secret: boolean }[];
  drift?: { names: string[]; since?: string };
}

const SCOPE: Record<string, string> = {
  resource: "This resource",
  environment: "Environment",
  project: "Project",
  workspace: "Workspace",
  predefined: "Platform",
  zero: "Zero secret",
};

/** What the resource's processes receive, whether it differs from what runs, and the export. */
export function Received(props: { resource: string; name: string }) {
  const [config, { refetch }] = useLiveQuery(
    () => api.get<Resolved>(`/v1/secrets/resources/${q(props.resource)}/config`),
    topics,
  );
  const [busy, setBusy] = createSignal(false);

  const download = async (secrets: boolean) => {
    setBusy(true);
    try {
      const path = `/v1/secrets/resources/${q(props.resource)}/variables:export`;
      const result = secrets
        ? await api.post<{ text: string }>(path, { secrets: true })
        : await api.get<{ text: string }>(path);
      saveFile(`${props.name}.env`, result.text);
      if (secrets) {
        toast("Exported with secret values", {
          description: "The export is in the audit log.",
          tone: "info",
        });
      }
    } catch (error) {
      failed("export the variables", error);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Section
      title="What it receives"
      description="Every name its processes get, where each comes from, and the plain values. Secrets show as <set>."
      actions={
        <div class="flex gap-2">
          <Button
            size="sm"
            variant="secondary"
            loading={busy()}
            onClick={() => void download(false)}
          >
            <Download class="h-4 w-4" /> Download .env
          </Button>
          <Show when={can("secrets:manage")}>
            <Button size="sm" variant="ghost" loading={busy()} onClick={() => void download(true)}>
              With secret values
            </Button>
          </Show>
        </div>
      }
    >
      <Loaded resource={config} subject="the configuration" onRetry={refetch}>
        {(c) => (
          <>
            <Show when={c().drift}>
              {(drift) => (
                <Alert tone="warning" title="Configuration changed" class="mb-4">
                  {driftNames(drift().names)} {drift().names.length === 1 ? "differs" : "differ"}{" "}
                  from what the running release holds. Deploy the resource to apply the change.
                </Alert>
              )}
            </Show>
            <Show
              when={c().env.length > 0 || (c().files ?? []).length > 0}
              fallback={
                <EmptyState
                  class="py-8"
                  title="It receives nothing yet"
                  description="Add a variable above, or share one from the project or the workspace."
                />
              }
            >
              <Table>
                <THead>
                  <tr>
                    <Th>Name</Th>
                    <Th>Value</Th>
                    <Th>From</Th>
                  </tr>
                </THead>
                <tbody>
                  <For each={c().env}>
                    {(v) => (
                      <Tr>
                        <Td>
                          <code class="text-xs font-medium">{v.name}</code>
                        </Td>
                        <Td>
                          <code class="break-all text-xs">
                            {v.secret ? "<set>" : (v.value.split("\n")[0] ?? "")}
                          </code>
                        </Td>
                        <Td class="text-muted-foreground">
                          {SCOPE[v.source.scope] ?? v.source.scope}
                        </Td>
                      </Tr>
                    )}
                  </For>
                  <For each={c().files ?? []}>
                    {(f) => (
                      <Tr>
                        <Td>
                          <code class="text-xs font-medium">{f.name}</code>
                        </Td>
                        <Td>
                          <code class="break-all text-xs">→ {f.mount_path}</code>
                        </Td>
                        <Td class="text-muted-foreground">File</Td>
                      </Tr>
                    )}
                  </For>
                </tbody>
              </Table>
            </Show>
          </>
        )}
      </Loaded>
    </Section>
  );
}
