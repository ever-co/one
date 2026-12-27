import { api, problemMessage, refusalCode } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, Field, Input, NativeSelect, Textarea, toast } from "@ever-one/ui";
import { createMemo, createSignal, For, Match, Show, Switch } from "solid-js";
import {
  currentOptions,
  type FormField,
  formFor,
  type InstalledPlugin,
  initialValues,
  secretNames,
  toOptions,
} from "./model";

export const pluginPath = (name: string, action: string) =>
  `/v1/integrations/${encodeURIComponent(name)}/${action}`;

const secretsHref = (slug: string) => `/projects/${encodeURIComponent(slug)}/secrets`;

function FieldInput(props: {
  field: FormField;
  id: string;
  value: string;
  invalid: boolean;
  onInput: (value: string) => void;
}) {
  return (
    <Switch>
      <Match when={props.field.kind === "enum"}>
        <NativeSelect
          id={props.id}
          value={props.value}
          aria-invalid={props.invalid}
          onChange={(e) => props.onInput(e.currentTarget.value)}
        >
          <Show when={!props.field.required || props.value === ""}>
            <option value="">Not set</option>
          </Show>
          <For each={props.field.choices}>
            {(choice) => <option value={String(choice)}>{String(choice)}</option>}
          </For>
        </NativeSelect>
      </Match>
      <Match when={props.field.kind === "boolean"}>
        <NativeSelect
          id={props.id}
          value={props.value}
          aria-invalid={props.invalid}
          onChange={(e) => props.onInput(e.currentTarget.value)}
        >
          <Show when={!props.field.required || props.value === ""}>
            <option value="">Not set</option>
          </Show>
          <option value="true">On</option>
          <option value="false">Off</option>
        </NativeSelect>
      </Match>
      <Match when={props.field.kind === "json"}>
        <Textarea
          id={props.id}
          class="font-mono text-xs"
          rows={4}
          spellcheck={false}
          placeholder="JSON"
          value={props.value}
          aria-invalid={props.invalid}
          onInput={(e) => props.onInput(e.currentTarget.value)}
        />
      </Match>
      <Match when={props.field.kind === "number" || props.field.kind === "integer"}>
        <Input
          id={props.id}
          type="number"
          inputmode={props.field.kind === "integer" ? "numeric" : "decimal"}
          step={props.field.kind === "integer" ? "1" : "any"}
          min={props.field.minimum ?? undefined}
          max={props.field.maximum ?? undefined}
          value={props.value}
          aria-invalid={props.invalid}
          onInput={(e) => props.onInput(e.currentTarget.value)}
        />
      </Match>
      <Match when={props.field.kind === "string"}>
        <Input
          id={props.id}
          autocomplete="off"
          spellcheck={false}
          placeholder={props.field.secret ? "SECRET_NAME" : undefined}
          value={props.value}
          aria-invalid={props.invalid}
          onInput={(e) => props.onInput(e.currentTarget.value)}
        />
      </Match>
    </Switch>
  );
}

function hint(field: FormField): string | undefined {
  if (field.secret) {
    return `${field.description ? `${field.description} ` : ""}Name the secret (e.g. OPENAI_API_KEY), not its value.`;
  }
  if (field.kind === "json") {
    return `${field.description ? `${field.description} ` : ""}As JSON.`;
  }
  return field.description || undefined;
}

/**
 * The options of one plugin: a form generated from its `configSchema` (strings, numbers,
 * booleans, enums), or one JSON object when the schema is more than that. Options name secrets;
 * the server refuses values that look like one (`secret-value-rejected`).
 */
export function ConfigDialog(props: {
  plugin: InstalledPlugin;
  slug: string;
  onClose: () => void;
  onSent: () => void;
}) {
  const form = createMemo(() => formFor(props.plugin.configSchema));
  const fields = () => {
    const f = form();
    return f.kind === "fields" ? f.fields : null;
  };
  const [values, setValues] = createSignal<Record<string, string>>(
    initialValues(form(), currentOptions(props.plugin)),
  );
  const [errors, setErrors] = createSignal<Record<string, string>>({});
  const [refusal, setRefusal] = createSignal<{ secret: boolean; message: string } | null>(null);
  const [busy, setBusy] = createSignal(false);
  const secrets = () => secretNames(props.plugin.secretDescriptors);
  const set = (key: string, value: string) => setValues((all) => ({ ...all, [key]: value }));

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setRefusal(null);
    const parsed = toOptions(form(), values());
    if (!parsed.ok) {
      setErrors(parsed.errors);
      return;
    }
    setErrors({});
    setBusy(true);
    try {
      await api.post(pluginPath(props.plugin.name, "config"), {
        project: props.slug,
        options: parsed.options,
      });
      toast(`Saving options for ${props.plugin.name}`, {
        description:
          "It runs on a runner and is pushed to ever.yml as you; the list updates after.",
        tone: "success",
      });
      props.onSent();
      props.onClose();
    } catch (error) {
      setRefusal({
        secret: refusalCode(error) === "secret-value-rejected",
        message: problemMessage(error),
      });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Configure ${props.plugin.name}`}
      description="Options are written to the project's ever.yml through the framework's own 0 plugin config."
      class="max-w-xl"
    >
      <form class="space-y-4" onSubmit={submit}>
        <Show when={refusal()}>
          {(r) => (
            <Show
              when={r().secret}
              fallback={
                <Alert tone="danger" title="Not saved">
                  {r().message}
                </Alert>
              }
            >
              <Alert tone="danger" title="Options name secrets, they don't hold them">
                One of the values looks like a secret (a token, a key, a password in a URL). Put the
                value in{" "}
                <a href={secretsHref(props.slug)} class="underline">
                  this project's secrets
                </a>{" "}
                and enter its name here instead.
              </Alert>
            </Show>
          )}
        </Show>
        <Show when={secrets().length > 0}>
          <div class="rounded-lg border border-border px-3 py-2 text-xs">
            <p class="mb-1 font-medium">This plugin reads these secrets</p>
            <ul class="space-y-0.5">
              <For each={secrets()}>
                {(s) => (
                  <li>
                    <code>{s.name}</code>
                    <Show when={s.description}>
                      <span class="text-muted-foreground"> — {s.description}</span>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
            <a
              href={secretsHref(props.slug)}
              class="mt-1 inline-block text-primary hover:underline"
            >
              Set their values in Secrets
            </a>
          </div>
        </Show>
        <Switch>
          <Match when={fields()}>
            {(list) => (
              <div class="max-h-[55vh] space-y-4 overflow-y-auto pr-1">
                <For each={list()}>
                  {(field) => {
                    const id = `option-${field.key.replace(/[^\w-]/g, "_")}`;
                    return (
                      <Field
                        label={field.required ? field.label : `${field.label} (optional)`}
                        for={id}
                        hint={hint(field)}
                        error={errors()[field.key] ?? null}
                      >
                        <FieldInput
                          field={field}
                          id={id}
                          value={values()[field.key] ?? ""}
                          invalid={Boolean(errors()[field.key])}
                          onInput={(v) => set(field.key, v)}
                        />
                      </Field>
                    );
                  }}
                </For>
              </div>
            )}
          </Match>
          <Match when={form().kind === "json"}>
            <Field
              label="Options"
              for="options-json"
              hint={
                props.plugin.configSchema === undefined || props.plugin.configSchema === null
                  ? "This plugin publishes no schema; its options are one JSON object."
                  : "This plugin's options are more than a simple form; edit them as one JSON object."
              }
              error={errors()[""] ?? null}
            >
              <Textarea
                id="options-json"
                class="font-mono text-xs"
                rows={10}
                spellcheck={false}
                value={values()[""] ?? ""}
                aria-invalid={Boolean(errors()[""])}
                onInput={(e) => set("", e.currentTarget.value)}
              />
            </Field>
          </Match>
        </Switch>
        <div class="flex justify-end gap-3">
          <Button variant="secondary" onClick={props.onClose}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            Save options
          </Button>
        </div>
      </form>
    </Dialog>
  );
}
