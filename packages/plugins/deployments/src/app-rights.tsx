import { api, can, me, useLiveQuery } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, formatDateTime, Section } from "@ever-one/ui";
import { createSignal, For, Show } from "solid-js";

interface Item {
  id: string;
  kind: string;
  title: string;
  version: number;
  state: string;
  environment_id: string;
}
interface Page {
  items: Item[];
  next: string | null;
}
interface Rights extends Item {
  expires_at: string;
  bound_to: string;
  payload_hash: string;
  facts: { environment: string; resource: string };
  payload: { host: string; target: string; gateway: string; wider: string[]; envelope: string };
}
const path = "/v1/approvals/inbox";
const url = (id: string) => `${path}/${encodeURIComponent(id)}`;
const pinned = (digest: string) => /^sha256:[a-f0-9]{64}$/.test(digest);

export function AppRights(props: { workspace: string }) {
  const [cursor, setCursor] = createSignal("");
  const [requests, { refetch }] = useLiveQuery(
    () => api.get<Page>(cursor() ? `${path}?before=${encodeURIComponent(cursor())}` : path),
    () => [`approvals:${props.workspace}`],
  );
  const [selected, select] = createSignal<Rights>();
  const [busy, setBusy] = createSignal(false);
  const [message, setMessage] = createSignal("");
  const [error, setError] = createSignal("");
  const list = () =>
    requests.error
      ? []
      : (requests()?.items ?? []).filter((r) => r.kind === "app.rights" && r.state === "pending");
  const canRead = () => me()?.workspace.id === props.workspace && can("approvals:read");
  const current = (r: Rights) =>
    list().some((item) => item.id === r.id && item.version === r.version);
  const writable = (r: Rights) =>
    canRead() && can("app-gateway:manage") && current(r) && Date.parse(r.expires_at) > Date.now();
  function page(before: string) {
    setCursor(before);
    void refetch();
  }
  async function review(item: Item) {
    if (!canRead() || busy()) return;
    setBusy(true);
    setError("");
    setMessage("");
    try {
      const r = await api.get<Rights>(url(item.id));
      if (
        r.id !== item.id ||
        r.version !== item.version ||
        r.kind !== "app.rights" ||
        r.state !== "pending" ||
        r.environment_id !== item.environment_id ||
        !pinned(r.bound_to) ||
        !pinned(r.payload_hash) ||
        !pinned(r.payload.envelope) ||
        !r.payload.wider.length ||
        !r.payload.wider.every((line) => typeof line === "string")
      )
        throw new Error();
      select(r);
    } catch {
      setError("Could not load this request. Refresh the list and check the current version.");
    } finally {
      setBusy(false);
    }
  }
  async function answer(r: Rights, decision: "approve" | "reject") {
    if (busy() || !writable(r) || selected() !== r) return;
    setBusy(true);
    try {
      const result = await api.post<Rights>(url(r.id), {
        decision,
        version: r.version,
        payload_hash: r.payload_hash,
        bound_to: r.bound_to,
      });
      const expected = decision === "approve" ? "approved" : "rejected";
      if (
        result.id !== r.id ||
        result.state !== expected ||
        result.version !== r.version ||
        result.payload_hash !== r.payload_hash ||
        result.bound_to !== r.bound_to
      )
        throw new Error();
      setMessage(`App permissions for ${r.payload.host} ${expected}.`);
    } catch {
      setError(
        "Check the latest request before deciding again. Your permission, session or the release may have changed.",
      );
    } finally {
      select(undefined);
      setBusy(false);
      void refetch();
    }
  }
  return (
    <Show
      when={
        requests.error ||
        error() ||
        message() ||
        list().length ||
        cursor() ||
        requests()?.next ||
        selected()
      }
    >
      <Section title="App permissions">
        <div class="space-y-3 pb-5 text-sm">
          <Show when={requests.error || error()}>
            <Alert tone="danger" title={error() || "App permissions are unavailable."} />
          </Show>
          <Show when={message()}>
            <p role="status">{message()}</p>
          </Show>
          <For each={list()}>
            {(item) => (
              <div class="flex flex-wrap items-center justify-between gap-3 border-b border-border py-3">
                <div class="min-w-0 [overflow-wrap:anywhere]">
                  <p class="font-medium">{item.title}</p>
                  <p class="text-xs text-muted-foreground">
                    {item.environment_id} · Version {item.version}
                  </p>
                </div>
                <Button variant="secondary" disabled={busy()} onClick={() => void review(item)}>
                  Review permissions
                </Button>
              </div>
            )}
          </For>
          <div class="flex flex-wrap gap-2">
            <Show when={cursor()}>
              <Button variant="secondary" onClick={() => page("")}>
                Newest requests
              </Button>
            </Show>
            <Show when={!requests.error && requests()?.next}>
              {(next) => (
                <Button variant="secondary" onClick={() => page(next())}>
                  Older requests
                </Button>
              )}
            </Show>
            <Button
              variant="ghost"
              onClick={() => {
                setError("");
                void refetch();
              }}
            >
              Refresh permissions
            </Button>
          </div>
        </div>
        <Show when={selected()} keyed>
          {(r) => (
            <Dialog
              open
              onOpenChange={(open) => {
                if (!open && !busy()) select(undefined);
              }}
              title={`Permissions for ${r.payload.host}`}
              description={`${me()?.workspace.name ?? "Team"} · ${r.facts.environment} · Expires ${formatDateTime(r.expires_at)}`}
              footer={
                <>
                  <Button variant="secondary" disabled={busy()} onClick={() => select(undefined)}>
                    Close
                  </Button>
                  <Show when={writable(r)}>
                    <Button
                      variant="destructive"
                      disabled={busy()}
                      onClick={() => void answer(r, "reject")}
                    >
                      Reject
                    </Button>
                    <Button loading={busy()} onClick={() => void answer(r, "approve")}>
                      Grant permissions
                    </Button>
                  </Show>
                </>
              }
            >
              <div class="space-y-4 text-sm [overflow-wrap:anywhere]">
                <div>
                  <p class="font-medium">New or expanded access</p>
                  <ul class="mt-2 list-disc space-y-2 pl-5">
                    <For each={r.payload.wider}>{(line) => <li>{line}</li>}</For>
                  </ul>
                </div>
                <dl class="space-y-3">
                  <div>
                    <dt class="text-muted-foreground">Resource and target</dt>
                    <dd>
                      {r.facts.resource} · {r.payload.target}
                    </dd>
                  </div>
                  <div>
                    <dt class="text-muted-foreground">Gateway</dt>
                    <dd>{r.payload.gateway}</dd>
                  </div>
                  <div>
                    <dt class="text-muted-foreground">Package digest</dt>
                    <dd>
                      <code class="text-xs">{r.bound_to}</code>
                    </dd>
                  </div>
                  <div>
                    <dt class="text-muted-foreground">Signed release</dt>
                    <dd>
                      <code class="text-xs">{r.payload.envelope}</code>
                    </dd>
                  </div>
                </dl>
                <Show when={!writable(r)}>
                  <p>Only a gateway manager can decide a current, pending request.</p>
                </Show>
              </div>
            </Dialog>
          )}
        </Show>
      </Section>
    </Show>
  );
}
