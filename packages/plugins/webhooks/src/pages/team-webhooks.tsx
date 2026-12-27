import { api, can, me, problemMessage, useLiveQuery, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  EmptyState,
  formatDateTime,
  Loaded,
  PageHeader,
  Section,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Plus from "lucide-solid/icons/plus";
import Webhook from "lucide-solid/icons/webhook";
import { createResource, createSignal, For, Show } from "solid-js";
import {
  type Confirmation,
  ConfirmDialog,
  EndpointDialog,
  endpointPath,
  SecretDialog,
} from "../dialogs";
import { EndpointSheet } from "../endpoint-sheet";
import {
  type Endpoint,
  type EventType,
  eventsSummary,
  health,
  type Secret,
  SIGNATURE_HEADERS,
} from "../model";

// ── /settings/webhooks ──────────────────────────────────────────────────────

const topics = () => (me() ? [`webhooks:${me()?.workspace.id}`] : []);

/** How a receiver checks that a request came from Ever One. */
function VerifyNote(props: { eventTypes: EventType[] }) {
  return (
    <Section
      title="Verify signatures"
      description="Every request is signed per Standard Webhooks. Verify signatures with any Standard Webhooks library and the endpoint's whsec_ secret, and reject what doesn't match."
    >
      <dl class="grid gap-x-4 gap-y-2 text-sm sm:grid-cols-[minmax(0,auto)_minmax(0,1fr)]">
        <For each={SIGNATURE_HEADERS}>
          {(h) => (
            <>
              <dt>
                <code class="text-xs font-medium">{h.name}</code>
              </dt>
              <dd class="text-muted-foreground">{h.description}</dd>
            </>
          )}
        </For>
      </dl>
      <p class="mt-3 text-xs text-muted-foreground">
        A delivery that fails is retried for up to a day and a half; an endpoint that keeps failing
        for five days is disabled.
      </p>
      <Show when={props.eventTypes.length > 0}>
        <details class="mt-4 text-sm">
          <summary class="cursor-pointer font-medium">
            {props.eventTypes.length} event types
          </summary>
          <ul class="mt-2 space-y-1.5">
            <For each={props.eventTypes}>
              {(t) => (
                <li>
                  <code class="text-xs">{t.type}</code>
                  <span class="text-muted-foreground"> — {t.description}</span>
                  <Show when={t.fields.length > 0}>
                    <span class="block text-xs text-subtle-foreground">
                      data: {t.fields.join(", ")}
                    </span>
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </details>
      </Show>
    </Section>
  );
}

export default function TeamWebhooks() {
  const [search, setSearch] = useSearchParams();
  const [endpoints, { refetch }] = useLiveQuery(() => api.get<Endpoint[]>("/v1/webhooks"), topics);
  const [eventTypes] = createResource(() => api.get<EventType[]>("/v1/webhooks/event-types"));
  const [adding, setAdding] = createSignal(false);
  const [editing, setEditing] = createSignal<Endpoint | null>(null);
  const [secret, setSecret] = createSignal<{ title: string; value: string } | null>(null);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);
  const manage = () => can("webhooks:manage");
  const list = () => (endpoints.error ? [] : (endpoints() ?? []));
  const types = () => (eventTypes.error ? [] : (eventTypes() ?? []));
  const openId = () =>
    typeof search.endpoint === "string" && search.endpoint ? search.endpoint : null;
  const open = (id: string | undefined) => setSearch({ endpoint: id });

  const setEnabled = async (endpoint: Endpoint, enabled: boolean) => {
    try {
      await api.patch(endpointPath(endpoint.id), { enabled });
      toast(enabled ? "Endpoint re-enabled" : "Endpoint disabled", {
        description: enabled ? "New events are sent to it again." : undefined,
        tone: "success",
      });
      refetch();
    } catch (error) {
      toast(enabled ? "Could not re-enable" : "Could not disable", {
        description: problemMessage(error),
        tone: "danger",
      });
    }
  };

  const confirmDisable = (endpoint: Endpoint) =>
    setConfirmation({
      title: "Disable this endpoint?",
      description: `Nothing is sent to ${endpoint.url} until it is re-enabled. Events in between are not queued for it.`,
      action: "Disable",
      destructive: true,
      run: () => setEnabled(endpoint, false),
      failure: "Could not disable",
    });

  const confirmRotate = (endpoint: Endpoint) =>
    setConfirmation({
      title: "Rotate the signing secret?",
      description:
        "The current secret stops working at once: the endpoint rejects requests until it has the new one.",
      action: "Rotate",
      destructive: true,
      run: async () => {
        const rotated = await api.post<Secret>(`${endpointPath(endpoint.id)}/rotate`);
        setSecret({ title: "New signing secret", value: rotated.secret });
      },
      failure: "Could not rotate the secret",
    });

  const confirmDelete = (endpoint: Endpoint) =>
    setConfirmation({
      title: "Delete this endpoint?",
      description: `${endpoint.url} gets no more events, and its delivery history is deleted with it.`,
      action: "Delete",
      destructive: true,
      run: async () => {
        await api.delete(endpointPath(endpoint.id));
        toast("Endpoint deleted");
        open(undefined);
        refetch();
      },
      failure: "Could not delete the endpoint",
    });

  return (
    <>
      <PageHeader
        title="Webhooks"
        description="Signed requests to your endpoints when something happens in this team: deploys, domains, secrets, members."
        icon={<Webhook class="h-4 w-4" />}
        actions={
          <Show when={manage() && !endpoints.error}>
            <Button onClick={() => setAdding(true)}>
              <Plus class="h-4 w-4" /> Add endpoint
            </Button>
          </Show>
        }
      />
      <Loaded resource={endpoints} subject="webhooks" onRetry={refetch}>
        {(rows) => (
          <>
            <Show
              when={rows().length > 0}
              fallback={
                <EmptyState
                  class="mb-6"
                  icon={<Webhook class="h-5 w-5" />}
                  title="No endpoints yet"
                  description={
                    manage()
                      ? "Add an HTTPS endpoint, and Ever One sends it a signed POST for each event you pick."
                      : "A team admin can add endpoints that get a signed POST for each event."
                  }
                  action={
                    <Show when={manage()}>
                      <Button onClick={() => setAdding(true)}>
                        <Plus class="h-4 w-4" /> Add endpoint
                      </Button>
                    </Show>
                  }
                />
              }
            >
              <Section title="Endpoints" description="Open one for its deliveries and actions.">
                <Table>
                  <THead>
                    <tr>
                      <Th>Endpoint</Th>
                      <Th>Events</Th>
                      <Th>Status</Th>
                      <Th align="right">Added</Th>
                    </tr>
                  </THead>
                  <tbody>
                    <For each={rows()}>
                      {(endpoint) => (
                        <Tr onClick={() => open(endpoint.id)}>
                          <Td class="max-w-xs">
                            <button
                              type="button"
                              data-row-opener
                              class="block max-w-full truncate text-left font-mono font-medium hover:text-primary hover:underline"
                              title={endpoint.url}
                              onClick={(e) => {
                                e.stopPropagation();
                                open(endpoint.id);
                              }}
                            >
                              {endpoint.url}
                            </button>
                            <Show when={endpoint.description}>
                              <span class="block truncate text-muted-foreground">
                                {endpoint.description}
                              </span>
                            </Show>
                          </Td>
                          <Td class="text-muted-foreground">
                            {eventsSummary(endpoint.event_types)}
                          </Td>
                          <Td>
                            <div class="flex flex-wrap items-center gap-2">
                              <Badge tone={health(endpoint).tone}>{health(endpoint).label}</Badge>
                              <Show when={!endpoint.enabled && manage()}>
                                <Button
                                  size="sm"
                                  variant="ghost"
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    void setEnabled(endpoint, true);
                                  }}
                                >
                                  Re-enable
                                </Button>
                              </Show>
                            </div>
                            <Show when={!endpoint.enabled && endpoint.disabled_reason}>
                              <span class="mt-1 block text-muted-foreground">
                                {endpoint.disabled_reason}
                              </span>
                            </Show>
                            <Show when={endpoint.enabled && endpoint.failing_since}>
                              <span class="mt-1 block text-muted-foreground">
                                Failing since {formatDateTime(endpoint.failing_since)}
                              </span>
                            </Show>
                          </Td>
                          <Td align="right" class="text-muted-foreground">
                            {formatDateTime(endpoint.created_at)}
                          </Td>
                        </Tr>
                      )}
                    </For>
                  </tbody>
                </Table>
              </Section>
            </Show>
            <VerifyNote eventTypes={types()} />
          </>
        )}
      </Loaded>

      {/* Keyed by id: a live refresh of the same endpoint keeps the drawer (and its deliveries). */}
      <Show when={openId()} keyed>
        {(id) => (
          <Show when={list().find((e) => e.id === id)}>
            {(endpoint) => (
              <EndpointSheet
                endpoint={endpoint()}
                topics={topics}
                onClose={() => open(undefined)}
                onEdit={() => setEditing(endpoint())}
                onRotate={() => confirmRotate(endpoint())}
                onDisable={() => confirmDisable(endpoint())}
                onEnable={() => void setEnabled(endpoint(), true)}
                onDelete={() => confirmDelete(endpoint())}
              />
            )}
          </Show>
        )}
      </Show>
      <Show when={adding()}>
        <EndpointDialog
          eventTypes={eventTypes}
          onClose={() => setAdding(false)}
          onSaved={refetch}
          onCreated={(created) => {
            setAdding(false);
            setSecret({ title: "Endpoint added: its signing secret", value: created.secret });
          }}
        />
      </Show>
      <Show when={editing()} keyed>
        {(endpoint) => (
          <EndpointDialog
            endpoint={endpoint}
            eventTypes={eventTypes}
            onClose={() => setEditing(null)}
            onSaved={refetch}
            onCreated={() => undefined}
          />
        )}
      </Show>
      <Show when={confirmation()} keyed>
        {(c) => <ConfirmDialog confirmation={c} onClose={() => setConfirmation(null)} />}
      </Show>
      <Show when={secret()} keyed>
        {(s) => <SecretDialog title={s.title} secret={s.value} onClose={() => setSecret(null)} />}
      </Show>
    </>
  );
}
