import { api, problemMessage, useNavigate } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  CopyAsCli,
  Dialog,
  Field,
  Input,
  NativeSelect,
  Textarea,
  toast,
} from "@ever-one/ui";
import { createEffect, createMemo, createSignal, For, Match, Show, Switch } from "solid-js";
import { creatableKinds } from "./model";
import {
  buildSpec,
  type CreateForm,
  createCommand,
  type Environment,
  type Kind,
  kindName,
  type Resource,
  resourceHref,
  validImage,
  validName,
} from "./shared";

/** What each kind is, in the words of someone choosing one. */
const KIND_HELP: Record<string, string> = {
  app: "Long-running processes from a container image, with ports and environment.",
  job: "A command from a container image, run once or on a schedule.",
  database: "A managed database of an engine and version.",
  volume: "Storage that outlives the processes that mount it.",
};

/**
 * The "New resource" dialog: a kind, an environment, a name, and the few fields the kind needs.
 * It sends `POST /v1/resources`, the same action as `ever-one resources create`, and shows that
 * command as you fill the form. A new resource has no target: the dialog says so before and after.
 */
export function CreateDialog(props: {
  slug: string;
  open: boolean;
  environments: Environment[];
  kinds: Kind[];
  /** The environment the list is filtered to, preselected. */
  environment?: string;
  onClose: (created: boolean) => void;
}) {
  const navigate = useNavigate();
  // A Zero site belongs to its Zero project; a kind managed elsewhere (an adopted thing) is made
  // by its owner, never by hand.
  const kindList = createMemo(() => creatableKinds(props.kinds));
  const [kind, setKind] = createSignal("app");
  const [environment, setEnvironment] = createSignal("");
  const [form, setForm] = createSignal<CreateForm>({ name: "" });
  const [touched, setTouched] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [refusal, setRefusal] = createSignal<string | null>(null);

  // Each opening starts clean, on the environment the list shows (or production).
  createEffect(() => {
    if (!props.open) return;
    setForm({ name: "" });
    setTouched(false);
    setRefusal(null);
    const names = props.environments.map((e) => e.name);
    setEnvironment(
      props.environment && names.includes(props.environment)
        ? props.environment
        : names.includes("production")
          ? "production"
          : (names[0] ?? ""),
    );
    if (!kindList().some((k) => k.id === kind())) setKind(kindList()[0]?.id ?? "app");
  });

  const set = (field: keyof CreateForm) => (event: { currentTarget: { value: string } }) => {
    setForm({ ...form(), [field]: event.currentTarget.value });
    setRefusal(null);
  };
  const name = () => form().name.trim();
  const built = createMemo(() => buildSpec(kind(), { ...form(), name: name() }));
  const nameError = () =>
    touched() && !validName(name())
      ? "A name starts with a letter and uses lower-case letters, digits and -, up to 41 characters."
      : null;
  // A wrong image is said at the image field; any other problem under the form.
  const imageError = () =>
    touched() && (kind() === "app" || kind() === "job") && !validImage((form().image ?? "").trim())
      ? "A registry path with an optional tag or digest, such as ghcr.io/acme/web:1.4. A bare name like nginx needs its registry path: docker.io/library/nginx."
      : null;
  const problem = () => (touched() && !imageError() ? (built().problem ?? null) : null);
  const selected = () => kindList().find((k) => k.id === kind());
  const command = () =>
    createCommand(props.slug, environment() || "<environment>", kind(), name(), built().spec ?? {});

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setTouched(true);
    const result = built();
    if (!validName(name()) || result.problem !== undefined || !environment()) return;
    setBusy(true);
    try {
      const made = await api.post<Resource>("/v1/resources", {
        project: props.slug,
        environment: environment(),
        kind: kind(),
        name: name(),
        spec: result.spec,
      });
      toast(`${made.name} created`, {
        tone: "success",
        description:
          made.status.phase === "pending-target"
            ? "It is waiting for a target: set where it runs under its Settings."
            : undefined,
      });
      props.onClose(true);
      navigate(resourceHref(props.slug, made.environment, made.name));
    } catch (e) {
      // A refusal (a taken name, a spec the kind's schema rejects) stays in the form.
      setRefusal(problemMessage(e));
    }
    setBusy(false);
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => {
        if (!open) props.onClose(false);
      }}
      title="New resource"
      description="Something this project runs or keeps in one environment."
      class="max-h-[calc(100dvh-2rem)] max-w-xl overflow-y-auto"
    >
      <form class="space-y-4" onSubmit={submit} noValidate>
        <Show when={refusal()}>
          <Alert tone="danger" title="Not created">
            {refusal()}
          </Alert>
        </Show>
        <div class="grid gap-4 sm:grid-cols-2">
          <Field label="Kind" for="new-resource-kind" hint={KIND_HELP[kind()]}>
            <NativeSelect
              id="new-resource-kind"
              value={kind()}
              onChange={(e) => {
                setKind(e.currentTarget.value);
                setRefusal(null);
              }}
            >
              <For each={kindList()}>{(k) => <option value={k.id}>{kindName(k.id)}</option>}</For>
            </NativeSelect>
          </Field>
          <Field label="Environment" for="new-resource-env">
            <NativeSelect
              id="new-resource-env"
              value={environment()}
              onChange={(e) => setEnvironment(e.currentTarget.value)}
            >
              <For each={props.environments}>{(e) => <option value={e.name}>{e.name}</option>}</For>
            </NativeSelect>
          </Field>
        </div>
        <Show when={selected()?.provisional}>
          <Alert tone="warning" title="This kind is stored, not provisioned yet">
            Ever One keeps the definition of a {kindName(kind()).toLowerCase()} today, so manifests
            and references work. Nothing creates the real thing until its part of the platform is
            installed.
          </Alert>
        </Show>
        <Field
          label="Name"
          for="new-resource-name"
          hint="Unique in its environment, such as web or worker."
          error={nameError()}
        >
          <Input
            id="new-resource-name"
            autocomplete="off"
            autocapitalize="off"
            spellcheck={false}
            placeholder={kind() === "database" ? "db" : kind() === "volume" ? "data" : "web"}
            value={form().name}
            aria-invalid={nameError() ? "true" : undefined}
            onInput={set("name")}
          />
        </Field>
        <Switch>
          <Match when={kind() === "app"}>
            <Field
              label="Image"
              for="new-resource-image"
              hint="A registry path with an optional tag or digest: ghcr.io/acme/web:1.4"
              error={imageError()}
            >
              <Input
                id="new-resource-image"
                autocomplete="off"
                spellcheck={false}
                placeholder="ghcr.io/acme/web:1.4"
                value={form().image ?? ""}
                aria-invalid={imageError() ? "true" : undefined}
                onInput={set("image")}
              />
            </Field>
            <div class="grid gap-4 sm:grid-cols-2">
              <Field
                label="Port (optional)"
                for="new-resource-port"
                hint="The port it listens on, exposed publicly."
              >
                <Input
                  id="new-resource-port"
                  inputmode="numeric"
                  placeholder="8080"
                  value={form().port ?? ""}
                  onInput={set("port")}
                />
              </Field>
              <Field label="Replicas (optional)" for="new-resource-replicas" hint="Default 1.">
                <Input
                  id="new-resource-replicas"
                  inputmode="numeric"
                  placeholder="1"
                  value={form().replicas ?? ""}
                  onInput={set("replicas")}
                />
              </Field>
            </div>
            <Field
              label="Environment variables (optional)"
              for="new-resource-vars"
              hint="One NAME=value per line. Plain values only: a secret is referenced by name, never typed here."
            >
              <Textarea
                id="new-resource-vars"
                rows={3}
                class="font-mono text-xs"
                placeholder={"LOG_LEVEL=info"}
                value={form().env ?? ""}
                onInput={set("env")}
              />
            </Field>
          </Match>
          <Match when={kind() === "job"}>
            <Field
              label="Image"
              for="new-resource-image"
              hint="A registry path with an optional tag or digest."
              error={imageError()}
            >
              <Input
                id="new-resource-image"
                autocomplete="off"
                spellcheck={false}
                placeholder="ghcr.io/acme/tasks:1.4"
                value={form().image ?? ""}
                aria-invalid={imageError() ? "true" : undefined}
                onInput={set("image")}
              />
            </Field>
            <Field label="Command" for="new-resource-command" hint="One argument per line.">
              <Textarea
                id="new-resource-command"
                rows={3}
                class="font-mono text-xs"
                placeholder={"node\ntasks/nightly.js"}
                value={form().command ?? ""}
                onInput={set("command")}
              />
            </Field>
            <Field
              label="Schedule (optional)"
              for="new-resource-schedule"
              hint="Five cron fields, such as 0 3 * * * for every night at 03:00. Empty: it runs when asked."
            >
              <Input
                id="new-resource-schedule"
                class="font-mono"
                placeholder="0 3 * * *"
                value={form().schedule ?? ""}
                onInput={set("schedule")}
              />
            </Field>
          </Match>
          <Match when={kind() === "database"}>
            <div class="grid gap-4 sm:grid-cols-3">
              <Field label="Engine" for="new-resource-engine" hint="Such as postgres.">
                <Input
                  id="new-resource-engine"
                  placeholder="postgres"
                  value={form().engine ?? ""}
                  onInput={set("engine")}
                />
              </Field>
              <Field label="Version (optional)" for="new-resource-version">
                <Input
                  id="new-resource-version"
                  placeholder="17"
                  value={form().version ?? ""}
                  onInput={set("version")}
                />
              </Field>
              <Field label="Size, MiB (optional)" for="new-resource-size">
                <Input
                  id="new-resource-size"
                  inputmode="numeric"
                  placeholder="1024"
                  value={form().size_mib ?? ""}
                  onInput={set("size_mib")}
                />
              </Field>
            </div>
          </Match>
          <Match when={kind() === "volume"}>
            <Field label="Size, MiB (optional)" for="new-resource-size">
              <Input
                id="new-resource-size"
                inputmode="numeric"
                placeholder="1024"
                value={form().size_mib ?? ""}
                onInput={set("size_mib")}
              />
            </Field>
          </Match>
          <Match when={true}>
            <Field
              label="Spec (JSON, optional)"
              for="new-resource-json"
              hint="This kind has no form yet: its spec as a JSON object."
            >
              <Textarea
                id="new-resource-json"
                rows={5}
                class="font-mono text-xs"
                value={form().json ?? ""}
                onInput={set("json")}
              />
            </Field>
          </Match>
        </Switch>
        <Show when={problem()}>
          <p class="text-sm text-destructive" role="alert">
            {problem()}
          </p>
        </Show>
        <p class="text-xs text-muted-foreground">
          A new resource is a definition. It starts running once it is placed on a target, which you
          set on its page.
        </p>
        <CopyAsCli command={command()} />
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onClose(false)}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()} disabled={props.environments.length === 0}>
            Create resource
          </Button>
        </div>
      </form>
    </Dialog>
  );
}
