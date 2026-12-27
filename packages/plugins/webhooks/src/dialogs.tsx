import { api, problemMessage } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, Field, Input, toast } from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import Copy from "lucide-solid/icons/copy";
import { createSignal, For, type Resource, Show } from "solid-js";
import {
  type Endpoint,
  type EventType,
  endpointUrlError,
  groupEventTypes,
  type Secret,
} from "./model";

export const endpointPath = (id: string) => `/v1/webhooks/${encodeURIComponent(id)}`;

// ── the secret, once ────────────────────────────────────────────────────────

/**
 * A `whsec_…` signing secret, shown once: after this dialog closes, only rotating can reveal a
 * new one. The value lives in this component only; closing drops it.
 */
export function SecretDialog(props: { secret: string; title: string; onClose: () => void }) {
  const [copied, setCopied] = createSignal(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(props.secret);
      setCopied(true);
    } catch {
      toast("Could not copy", {
        description: "Select the secret and copy it by hand.",
        tone: "danger",
      });
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={props.title}
      description="Your endpoint verifies every request with this secret."
      footer={<Button onClick={() => props.onClose()}>Done</Button>}
    >
      <div class="space-y-4">
        <Alert tone="warning" title="Copy it now. You won't see it again.">
          <p class="mt-1">
            Ever One keeps it sealed and never shows it again. If it is lost, rotate the secret.
          </p>
        </Alert>
        <div class="flex gap-2">
          <Input
            readOnly
            aria-label="Signing secret"
            class="font-mono text-xs"
            value={props.secret}
            onFocus={(e) => e.currentTarget.select()}
          />
          <Button variant="secondary" onClick={() => void copy()}>
            <Show when={copied()} fallback={<Copy class="h-4 w-4" />}>
              <Check class="h-4 w-4" />
            </Show>
            {copied() ? "Copied" : "Copy"}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

// ── confirmations ───────────────────────────────────────────────────────────

export interface Confirmation {
  title: string;
  description: string;
  action: string;
  destructive?: boolean;
  run: () => Promise<unknown>;
  failure: string;
}

/** Delete, rotate and disable ask first. */
export function ConfirmDialog(props: { confirmation: Confirmation; onClose: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const run = async () => {
    setBusy(true);
    try {
      await props.confirmation.run();
      props.onClose();
    } catch (error) {
      toast(props.confirmation.failure, { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={props.confirmation.title}
      description={props.confirmation.description}
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button
            variant={props.confirmation.destructive ? "destructive" : "default"}
            loading={busy()}
            onClick={() => void run()}
          >
            {props.confirmation.action}
          </Button>
        </>
      }
    />
  );
}

// ── add / edit ──────────────────────────────────────────────────────────────

function EventPicker(props: {
  types: EventType[];
  selected: Set<string>;
  onToggle: (type: string) => void;
}) {
  return (
    <div class="max-h-64 space-y-3 overflow-y-auto rounded-lg border border-border p-3">
      <For each={groupEventTypes(props.types)}>
        {([group, types]) => (
          <fieldset class="space-y-1.5">
            <legend class="text-[11px] font-medium uppercase tracking-wide text-subtle-foreground">
              {group}
            </legend>
            <For each={types}>
              {(t) => (
                <label class="flex cursor-pointer items-start gap-2 text-sm">
                  <input
                    type="checkbox"
                    class="mt-0.5"
                    checked={props.selected.has(t.type)}
                    onChange={() => props.onToggle(t.type)}
                  />
                  <span class="min-w-0">
                    <code class="text-xs">{t.type}</code>
                    <span class="block text-xs text-muted-foreground">{t.description}</span>
                  </span>
                </label>
              )}
            </For>
          </fieldset>
        )}
      </For>
    </div>
  );
}

/**
 * Adds an endpoint (URL, description, events) or edits one (description, events — the URL is
 * the endpoint's identity: add a new one to change it). No events picked = every event.
 */
export function EndpointDialog(props: {
  endpoint?: Endpoint;
  eventTypes: Resource<EventType[]>;
  onClose: () => void;
  onSaved: () => void;
  onCreated: (created: Secret) => void;
}) {
  const editing = () => props.endpoint !== undefined;
  const [url, setUrl] = createSignal(props.endpoint?.url ?? "");
  const [touched, setTouched] = createSignal(false);
  const [description, setDescription] = createSignal(props.endpoint?.description ?? "");
  const [all, setAll] = createSignal((props.endpoint?.event_types ?? []).length === 0);
  const [selected, setSelected] = createSignal(new Set(props.endpoint?.event_types ?? []));
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const types = () => (props.eventTypes.error ? [] : (props.eventTypes() ?? []));
  const urlError = () => (editing() || !touched() ? null : endpointUrlError(url()));
  const eventsError = () =>
    !all() && selected().size === 0 ? "Pick at least one event, or send them all." : null;

  const toggle = (type: string) =>
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(type)) next.delete(type);
      else next.add(type);
      return next;
    });

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setTouched(true);
    setError(null);
    if ((!editing() && endpointUrlError(url())) || eventsError()) return;
    const event_types = all() ? [] : [...selected()].sort();
    setBusy(true);
    try {
      if (props.endpoint) {
        await api.patch(endpointPath(props.endpoint.id), {
          description: description().trim(),
          event_types,
        });
        toast("Endpoint saved", { tone: "success" });
        props.onSaved();
        props.onClose();
      } else {
        const created = await api.post<Secret>("/v1/webhooks", {
          url: url().trim(),
          description: description().trim() || undefined,
          event_types,
        });
        props.onSaved();
        props.onCreated(created);
      }
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={editing() ? "Edit endpoint" : "Add an endpoint"}
      description={
        editing()
          ? "Change what it is for and which events it gets. To change the URL, add a new endpoint."
          : "Ever One sends each event as a signed POST. You get the signing secret once, next."
      }
      class="max-w-xl"
    >
      <form class="space-y-4" onSubmit={submit} novalidate>
        <Show when={error()}>
          <Alert tone="danger" title={editing() ? "Not saved" : "Not added"}>
            {error()}
          </Alert>
        </Show>
        <Field
          label="URL"
          for="webhook-url"
          hint={editing() ? undefined : "https:// (http only for localhost while you develop)."}
          error={urlError()}
        >
          <Input
            id="webhook-url"
            type="url"
            required
            autocomplete="off"
            spellcheck={false}
            placeholder="https://example.com/webhooks/ever"
            maxLength={2048}
            readOnly={editing()}
            value={url()}
            aria-invalid={urlError() !== null}
            onInput={(e) => setUrl(e.currentTarget.value)}
            onBlur={() => setTouched(url() !== "")}
          />
        </Field>
        <Field label="Description (optional)" for="webhook-description" hint="For your team.">
          <Input
            id="webhook-description"
            maxLength={200}
            placeholder="Deploy notifications for #ops"
            value={description()}
            onInput={(e) => setDescription(e.currentTarget.value)}
          />
        </Field>
        <div class="space-y-2">
          <p class="text-xs font-medium">Events</p>
          <label class="flex cursor-pointer items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={all()}
              onChange={(e) => setAll(e.currentTarget.checked)}
            />
            Every event, including ones added later
          </label>
          <Show when={!all()}>
            <Show
              when={types().length > 0}
              fallback={
                <p class="text-xs text-muted-foreground">
                  {props.eventTypes.loading
                    ? "Loading the event types…"
                    : "The event types could not be loaded; send every event for now."}
                </p>
              }
            >
              <EventPicker types={types()} selected={selected()} onToggle={toggle} />
            </Show>
            <Show when={eventsError()}>
              <p class="text-sm text-destructive" role="alert">
                {eventsError()}
              </p>
            </Show>
          </Show>
        </div>
        <div class="flex justify-end gap-3">
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            {editing() ? "Save" : "Add endpoint"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}
