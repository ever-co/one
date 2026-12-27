import { api, can, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  EmptyState,
  formatDateTime,
  Loaded,
  LoadMore,
  Sheet,
  toast,
} from "@ever-one/ui";
import Pencil from "lucide-solid/icons/pencil";
import RefreshCw from "lucide-solid/icons/refresh-cw";
import RotateCw from "lucide-solid/icons/rotate-cw";
import Send from "lucide-solid/icons/send";
import Trash from "lucide-solid/icons/trash";
import Webhook from "lucide-solid/icons/webhook";
import { createEffect, createSignal, For, type JSX, onCleanup, Show, untrack } from "solid-js";
import { endpointPath } from "./dialogs";
import {
  type Delivery,
  deliveryView,
  type Endpoint,
  eventsSummary,
  health,
  responseText,
  retryable,
} from "./model";

const PAGE = 25;
const MAX = 200;

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <div class="flex items-start justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <span class="shrink-0 text-muted-foreground">{props.label}</span>
      <span class="min-w-0 break-all text-right font-medium">{props.children}</span>
    </div>
  );
}

function DeliveryItem(props: { delivery: Delivery; onRetry: () => void; retrying: boolean }) {
  const d = () => props.delivery;
  const view = () => deliveryView(d().status);
  return (
    <li class="space-y-1 py-3 first:pt-0 last:pb-0">
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="flex min-w-0 items-center gap-2">
          <Badge tone={view().tone}>{view().label}</Badge>
          <code class="truncate text-xs">{d().event_type}</code>
        </div>
        <Show when={can("webhooks:manage") && retryable(d())}>
          <Button
            size="sm"
            variant="ghost"
            loading={props.retrying}
            onClick={() => props.onRetry()}
          >
            <RotateCw class="h-3.5 w-3.5" /> Retry
          </Button>
        </Show>
      </div>
      <p class="text-xs text-muted-foreground">
        {responseText(d())} · {d().attempts === 1 ? "1 attempt" : `${d().attempts} attempts`}
        <Show when={d().last_attempt_at}> · last {formatDateTime(d().last_attempt_at)}</Show>
        <Show when={d().status === "pending" && d().next_attempt_at}>
          {" "}
          · next {formatDateTime(d().next_attempt_at)}
        </Show>
      </p>
      <Show when={d().error || d().response}>
        <details class="text-xs">
          <summary class="cursor-pointer text-muted-foreground hover:text-foreground">
            {d().error ? "Error and response" : "Response"}
          </summary>
          <Show when={d().error}>
            <p class="mt-1 whitespace-pre-wrap break-words text-destructive">{d().error}</p>
          </Show>
          <Show when={d().response}>
            <pre class="mt-1 max-h-48 overflow-auto rounded-md bg-surface-secondary p-2 font-mono whitespace-pre-wrap break-all">
              {d().response}
            </pre>
          </Show>
        </details>
      </Show>
    </li>
  );
}

/** The endpoint's recent deliveries, newest first; pending ones are re-checked every 5 seconds. */
function Deliveries(props: { id: string; topics: () => string[]; refresh: number }) {
  const [limit, setLimit] = createSignal(PAGE);
  const [loadingMore, setLoadingMore] = createSignal(false);
  const [retrying, setRetrying] = createSignal<string | null>(null);
  const url = () => `${endpointPath(props.id)}/deliveries?limit=${untrack(limit)}`;
  const [deliveries, { refetch, mutate }] = useLiveQuery(
    () => api.get<Delivery[]>(url()),
    props.topics,
  );
  const list = () => (deliveries.error ? [] : (deliveries() ?? []));

  // A test or a retry was sent from this drawer: look again.
  createEffect((previous: number | undefined) => {
    const n = props.refresh;
    if (previous !== undefined && n !== previous) refetch();
    return n;
  });
  // Deliveries are not on the live topic; while one is pending, poll gently.
  createEffect(() => {
    if (!list().some((d) => d.status === "pending")) return;
    const timer = setInterval(refetch, 5000);
    onCleanup(() => clearInterval(timer));
  });

  const feed = {
    hasMore: () => list().length >= limit() && limit() < MAX,
    loadingMore,
    loadMore: async () => {
      setLoadingMore(true);
      try {
        setLimit((n) => Math.min(n + PAGE, MAX));
        mutate(await api.get<Delivery[]>(url()));
      } finally {
        setLoadingMore(false);
      }
    },
  };

  const retry = async (delivery: Delivery) => {
    setRetrying(delivery.id);
    try {
      await api.post(`/v1/webhooks/deliveries/${encodeURIComponent(delivery.id)}/retry`);
      toast("Sending it again", { tone: "success" });
      refetch();
    } catch (error) {
      toast("Could not retry", { description: problemMessage(error), tone: "danger" });
    } finally {
      setRetrying(null);
    }
  };

  return (
    <section>
      <div class="mb-2 flex items-center justify-between gap-2">
        <h3 class="text-sm font-semibold">Deliveries</h3>
        <Button size="sm" variant="ghost" onClick={refetch} aria-label="Refresh deliveries">
          <RefreshCw class="h-3.5 w-3.5" />
        </Button>
      </div>
      <Loaded resource={deliveries} subject="deliveries" onRetry={refetch}>
        {(rows) => (
          <Show
            when={rows().length > 0}
            fallback={
              <EmptyState
                class="py-8"
                icon={<Webhook class="h-5 w-5" />}
                title="No deliveries yet"
                description={
                  can("webhooks:manage")
                    ? "Send a test message, or wait for the next event."
                    : "Events this endpoint subscribes to show up here as they are sent."
                }
              />
            }
          >
            <ul class="divide-y divide-border">
              <For each={rows()}>
                {(d) => (
                  <DeliveryItem
                    delivery={d}
                    retrying={retrying() === d.id}
                    onRetry={() => void retry(d)}
                  />
                )}
              </For>
            </ul>
            <LoadMore feed={feed} />
          </Show>
        )}
      </Loaded>
    </section>
  );
}

/** One endpoint: its facts, its actions, and what was sent to it. */
export function EndpointSheet(props: {
  endpoint: Endpoint;
  topics: () => string[];
  onClose: () => void;
  onEdit: () => void;
  onRotate: () => void;
  onDisable: () => void;
  onEnable: () => void;
  onDelete: () => void;
}) {
  const [testing, setTesting] = createSignal(false);
  const [sent, setSent] = createSignal(0);
  const e = () => props.endpoint;
  const manage = () => can("webhooks:manage");

  const test = async () => {
    setTesting(true);
    try {
      await api.post(`${endpointPath(e().id)}/test`);
      toast("Test message sent", { description: "Its delivery shows below.", tone: "success" });
      setSent((n) => n + 1);
    } catch (error) {
      toast("Could not send a test", { description: problemMessage(error), tone: "danger" });
    } finally {
      setTesting(false);
    }
  };

  return (
    <Sheet
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={e().description || "Endpoint"}
      description={e().url}
    >
      <div class="space-y-6">
        <Show when={manage()}>
          <div class="flex flex-wrap gap-2">
            <Button
              size="sm"
              variant="secondary"
              loading={testing()}
              disabled={!e().enabled}
              title={e().enabled ? undefined : "Re-enable it to send a test."}
              onClick={() => void test()}
            >
              <Send class="h-3.5 w-3.5" /> Send test
            </Button>
            <Button size="sm" variant="secondary" onClick={() => props.onEdit()}>
              <Pencil class="h-3.5 w-3.5" /> Edit
            </Button>
            <Button size="sm" variant="secondary" onClick={() => props.onRotate()}>
              <RotateCw class="h-3.5 w-3.5" /> Rotate secret
            </Button>
            <Show when={e().enabled}>
              <Button size="sm" variant="secondary" onClick={() => props.onDisable()}>
                Disable
              </Button>
            </Show>
            <Button size="sm" variant="ghost" onClick={() => props.onDelete()}>
              <Trash class="h-3.5 w-3.5" /> Delete
            </Button>
          </div>
        </Show>
        <Show when={!e().enabled}>
          <Alert tone="warning" title="Disabled: nothing is sent to it">
            <Show when={e().disabled_reason}>
              <p class="mt-1">{e().disabled_reason}</p>
            </Show>
            <Show when={manage()}>
              <Button size="sm" variant="secondary" class="mt-3" onClick={() => props.onEnable()}>
                Re-enable
              </Button>
            </Show>
          </Alert>
        </Show>
        <Show when={e().enabled && e().failing_since}>
          <Alert tone="warning" title={`Failing since ${formatDateTime(e().failing_since)}`}>
            <p class="mt-1">
              Deliveries keep being retried. After five days of failures the endpoint is disabled.
            </p>
          </Alert>
        </Show>
        <div>
          <Row label="Status">
            <Badge tone={health(e()).tone}>{health(e()).label}</Badge>
          </Row>
          <Row label="URL">
            <code class="text-xs">{e().url}</code>
          </Row>
          <Row label="Events">{eventsSummary(e().event_types)}</Row>
          <Row label="Added">{formatDateTime(e().created_at)}</Row>
          <Row label="Id">
            <code class="text-xs">{e().id}</code>
          </Row>
        </div>
        <Show when={e().event_types.length > 2}>
          <div class="flex flex-wrap gap-1.5">
            <For each={e().event_types}>{(t) => <Badge>{t}</Badge>}</For>
          </div>
        </Show>
        {/* Keyed by id: a refreshed endpoint (same id) keeps its deliveries on screen. */}
        <Show when={e().id} keyed>
          {(id) => <Deliveries id={id} topics={props.topics} refresh={sent()} />}
        </Show>
      </div>
    </Sheet>
  );
}
