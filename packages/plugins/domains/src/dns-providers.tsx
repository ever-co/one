import { api, can, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Button,
  Dialog,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  Section,
  StatusChip,
  type StatusTone,
  toast,
} from "@ever-one/ui";
import { createSignal, For, Show } from "solid-js";
import { topics } from "./shared";

/** A connected zone (`domains.dns-providers`, spec H06 decision 14). The token is never shown. */
export interface DnsConnection {
  id: string;
  provider: string;
  zone: string;
  status: "connected" | "failing" | string;
  last_error: string | null;
  synced_at: string | null;
}

/** A record One manages in a connected zone (`domains.dns-records`). */
export interface ManagedRecord {
  id: string;
  name: string;
  type: string;
  value: string;
  purpose: string;
  state: "pending" | "written" | "conflict" | "failed" | string;
  foreign_value: string | null;
  replace_confirmed: boolean;
  last_error: string | null;
}

/** The providers One writes to, and what token each takes (docs: platform/domains). */
export const PROVIDERS: { id: string; label: string; token: string }[] = [
  {
    id: "cloudflare",
    label: "Cloudflare",
    token: "An API token with Zone → DNS → Edit for the zone.",
  },
  {
    id: "digitalocean",
    label: "DigitalOcean",
    token: "A personal access token with the domain read and write scopes.",
  },
  {
    id: "hetzner",
    label: "Hetzner",
    token: "A project API token with read and write access; the zone is in that project.",
  },
  {
    id: "route53",
    label: "Route 53",
    token: 'An access key as JSON: {"access_key_id": "…", "secret_access_key": "…"}.',
  },
];

const STATE: Record<string, { label: string; tone: StatusTone }> = {
  pending: { label: "Pending", tone: "neutral" },
  written: { label: "Written", tone: "success" },
  conflict: { label: "Waiting on a conflict", tone: "warning" },
  failed: { label: "Failed", tone: "danger" },
};

const action = <T,>(name: string, input: Record<string, unknown>) =>
  api.post<T>(`/v1/actions/${name}`, { input });

function Records(props: { connection: DnsConnection }) {
  const [records, { refetch }] = useLiveQuery(
    () => action<ManagedRecord[]>("domains.dns-records", { connection: props.connection.id }),
    topics,
  );
  const [replacing, setReplacing] = createSignal<ManagedRecord | null>(null);
  const [busy, setBusy] = createSignal(false);
  const confirm = async () => {
    const record = replacing();
    if (!record) return;
    setBusy(true);
    try {
      await action("domains.dns-replace", { record: record.id });
      toast("Replacement confirmed", {
        description: "The next sync replaces the record in the way.",
        tone: "success",
      });
      setReplacing(null);
      refetch();
    } catch (error) {
      toast("Could not confirm", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Loaded resource={records} subject="records" onRetry={refetch}>
      {(list) => (
        <Show
          when={list().length > 0}
          fallback={<p class="text-sm text-muted-foreground">No records managed here yet.</p>}
        >
          <ul class="divide-y divide-border text-sm">
            <For each={list()}>
              {(r) => (
                <li class="flex flex-wrap items-center gap-2 py-2">
                  <code>{r.type}</code>
                  <code class="break-all">{r.name}</code>
                  <span class="text-muted-foreground">→</span>
                  <code class="break-all">{r.value}</code>
                  <StatusChip
                    tone={STATE[r.state]?.tone ?? "neutral"}
                    label={STATE[r.state]?.label ?? r.state}
                  />
                  <Show when={r.state === "conflict" && r.foreign_value}>
                    <span class="text-muted-foreground">in the way: {r.foreign_value}</span>
                  </Show>
                  <Show when={r.last_error}>
                    <span class="text-destructive">{r.last_error}</span>
                  </Show>
                  <Show
                    when={r.state === "conflict" && !r.replace_confirmed && can("domains:write")}
                  >
                    <Button size="sm" variant="secondary" onClick={() => setReplacing(r)}>
                      Replace it
                    </Button>
                  </Show>
                </li>
              )}
            </For>
          </ul>
          <Dialog
            open={replacing() !== null}
            onOpenChange={(open) => !open && setReplacing(null)}
            title={`Replace the record at ${replacing()?.name ?? ""}?`}
            description={`Someone else's ${replacing()?.type ?? ""} record (${
              replacing()?.foreign_value ?? ""
            }) is in the way. The next sync replaces it with Ever One's; the audit log records who confirmed.`}
            footer={
              <>
                <Button variant="secondary" onClick={() => setReplacing(null)}>
                  Cancel
                </Button>
                <Button variant="destructive" loading={busy()} onClick={() => void confirm()}>
                  Replace
                </Button>
              </>
            }
          />
        </Show>
      )}
    </Loaded>
  );
}

function ConnectZone(props: { onConnected: () => void }) {
  const [provider, setProvider] = createSignal(PROVIDERS[0]?.id ?? "cloudflare");
  const [zone, setZone] = createSignal("");
  const [token, setToken] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const hint = () => PROVIDERS.find((p) => p.id === provider())?.token;
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      await action("domains.dns-connect", {
        provider: provider(),
        zone: zone().trim(),
        token: token(),
      });
      toast(`${zone().trim()} connected`, {
        description: "Ever One writes the records it needs there from now on.",
        tone: "success",
      });
      setZone("");
      setToken("");
      props.onConnected();
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <form
      class="mt-4 grid gap-4 sm:grid-cols-[10rem_1fr_1fr_auto] sm:items-start"
      onSubmit={submit}
    >
      <Field label="Provider" for="dns-provider">
        <NativeSelect
          id="dns-provider"
          value={provider()}
          onChange={(e) => setProvider(e.currentTarget.value)}
        >
          <For each={PROVIDERS}>{(p) => <option value={p.id}>{p.label}</option>}</For>
        </NativeSelect>
      </Field>
      <Field label="Zone" for="dns-zone" error={error()}>
        <Input
          id="dns-zone"
          required
          maxLength={253}
          autocomplete="off"
          spellcheck={false}
          placeholder="example.com"
          value={zone()}
          onInput={(e) => setZone(e.currentTarget.value.toLowerCase())}
        />
      </Field>
      <Field label="Token" for="dns-token" hint={hint()}>
        <Input
          id="dns-token"
          type="password"
          required
          autocomplete="off"
          value={token()}
          onInput={(e) => setToken(e.currentTarget.value)}
        />
      </Field>
      <Button type="submit" class="sm:mt-6" loading={busy()} disabled={!zone().trim() || !token()}>
        Connect
      </Button>
    </form>
  );
}

/**
 * Automatic DNS (spec H06 decisions 14, 14a): the zones the team connected, the records Ever One
 * manages in each (with a conflict to confirm), a sync now, a disconnect, and connecting a zone.
 */
export function DnsProviders() {
  const [connections, { refetch }] = useLiveQuery(
    () => action<DnsConnection[]>("domains.dns-providers", {}),
    topics,
  );
  const [open, setOpen] = createSignal<string | null>(null);
  const [leaving, setLeaving] = createSignal<DnsConnection | null>(null);
  const [busy, setBusy] = createSignal(false);
  const sync = async (c: DnsConnection) => {
    try {
      const done = await action<{ written: number; removed: number; conflicts?: number }>(
        "domains.dns-sync",
        { connection: c.id },
      );
      toast(`${c.zone} synced`, {
        description: `${done.written} written, ${done.removed} removed.`,
        tone: "success",
      });
      refetch();
    } catch (error) {
      toast("Could not sync", { description: problemMessage(error), tone: "danger" });
    }
  };
  const disconnect = async () => {
    const c = leaving();
    if (!c) return;
    setBusy(true);
    try {
      await action("domains.dns-disconnect", { connection: c.id });
      toast(`${c.zone} disconnected`);
      setLeaving(null);
      refetch();
    } catch (error) {
      toast("Could not disconnect", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Section
      title="Automatic DNS"
      description="Connect a zone and Ever One writes the records your domains and servers need there, and only those."
    >
      <Loaded resource={connections} subject="DNS zones" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={<p class="text-sm text-muted-foreground">No zone connected.</p>}
          >
            <ul class="divide-y divide-border">
              <For each={list()}>
                {(c) => (
                  <li class="py-3">
                    <div class="flex flex-wrap items-center gap-2">
                      <span class="font-medium">{c.zone}</span>
                      <span class="text-sm text-muted-foreground">
                        {PROVIDERS.find((p) => p.id === c.provider)?.label ?? c.provider}
                      </span>
                      <StatusChip
                        tone={c.status === "connected" ? "success" : "danger"}
                        label={c.status === "connected" ? "Connected" : "Failing"}
                      />
                      <Show when={c.synced_at}>
                        {(at) => (
                          <span class="text-xs text-subtle-foreground">
                            Synced {formatDateTime(at())}
                          </span>
                        )}
                      </Show>
                      <div class="ml-auto flex gap-2">
                        <Button
                          size="sm"
                          variant="ghost"
                          aria-expanded={open() === c.id}
                          onClick={() => setOpen(open() === c.id ? null : c.id)}
                        >
                          {open() === c.id ? "Hide records" : "Records"}
                        </Button>
                        <Show when={can("domains:write")}>
                          <Button size="sm" variant="secondary" onClick={() => void sync(c)}>
                            Sync now
                          </Button>
                          <Button size="sm" variant="ghost" onClick={() => setLeaving(c)}>
                            Disconnect
                          </Button>
                        </Show>
                      </div>
                    </div>
                    <Show when={c.last_error}>
                      <p class="mt-1 text-sm text-destructive">{c.last_error}</p>
                    </Show>
                    <Show when={open() === c.id}>
                      <div class="mt-2">
                        <Records connection={c} />
                      </div>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
      <Show when={can("domains:write")}>
        <ConnectZone onConnected={refetch} />
      </Show>
      <Dialog
        open={leaving() !== null}
        onOpenChange={(o) => !o && setLeaving(null)}
        title={`Disconnect ${leaving()?.zone ?? ""}?`}
        description="Every record Ever One wrote in the zone is removed; records you or others made stay as they are."
        footer={
          <>
            <Button variant="secondary" onClick={() => setLeaving(null)}>
              Cancel
            </Button>
            <Button variant="destructive" loading={busy()} onClick={() => void disconnect()}>
              Disconnect
            </Button>
          </>
        }
      />
    </Section>
  );
}
