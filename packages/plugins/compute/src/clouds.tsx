import { api } from "@ever-one/plugin-sdk";
import { Badge, Button, Dialog, Field, Input, Loaded, Section, toast } from "@ever-one/ui";
import CloudIcon from "lucide-solid/icons/cloud";
import { createSignal, For, type Resource, Show } from "solid-js";
import { type Confirmation, ConfirmDialog, RefusalAlert } from "./dialogs";
import {
  type ByoRates,
  type Cloud,
  cloudSummary,
  cloudsDescription,
  connectNote,
  tokenHint,
} from "./model";

const cloudPath = (id: string) => `/v1/compute/clouds/${encodeURIComponent(id)}`;

/** Connects the team's own account (or replaces its token). The token is write-only. */
function ConnectDialog(props: {
  cloud: Cloud;
  rates: ByoRates | null;
  onClose: () => void;
  onConnected: () => void;
}) {
  const [token, setToken] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<unknown>(null);
  const replacing = () => props.cloud.connected;

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    const value = token().trim();
    if (!value) return;
    setBusy(true);
    setError(null);
    try {
      await api.put(cloudPath(props.cloud.id), { token: value });
      setToken("");
      toast(replacing() ? `${props.cloud.name} token replaced` : `${props.cloud.name} connected`, {
        description: "Servers can now be created in it from Add server.",
        tone: "success",
      });
      props.onConnected();
      props.onClose();
    } catch (e) {
      setError(e);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={replacing() ? `Replace the ${props.cloud.name} token` : `Connect ${props.cloud.name}`}
      description={`Ever One checks the token with ${props.cloud.name}, then keeps it sealed. It is never shown again.`}
    >
      <form class="space-y-4" onSubmit={submit} novalidate>
        <Show when={error()}>
          {(e) => (
            <RefusalAlert error={e()} title={replacing() ? "Not replaced" : "Not connected"} />
          )}
        </Show>
        <Show when={!replacing() && connectNote(props.cloud, props.rates)}>
          {(note) => <p class="text-sm text-muted-foreground">{note()}</p>}
        </Show>
        <Field label="API token" for="cloud-token" hint={tokenHint(props.cloud)}>
          <Input
            id="cloud-token"
            type="password"
            required
            autocomplete="new-password"
            spellcheck={false}
            value={token()}
            onInput={(e) => setToken(e.currentTarget.value)}
          />
        </Field>
        <div class="flex justify-end gap-3">
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()} disabled={!token().trim()}>
            {replacing() ? "Replace token" : "Connect"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/**
 * The cloud providers this installation has: whether it offers managed servers there, and whether
 * the team connected its own account to create servers in.
 */
export function CloudsSection(props: {
  /** The section's heading (default "Clouds"). */
  title?: string;
  clouds: Resource<Cloud[]>;
  refetch: () => void;
  manage: boolean;
  /** Billing's BYO rates (`null` without billing: no fee is shown). */
  rates?: ByoRates | null;
}) {
  const [connecting, setConnecting] = createSignal<Cloud | null>(null);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);

  const disconnect = (cloud: Cloud) =>
    setConfirmation({
      title: `Disconnect ${cloud.name}?`,
      description:
        "Ever One forgets the token. Servers it created there keep running, but it can't create new ones in this account, or remove the ones it made, until it is connected again.",
      action: "Disconnect",
      destructive: true,
      run: async () => {
        await api.delete(cloudPath(cloud.id));
        toast(`${cloud.name} disconnected`);
        props.refetch();
      },
      failure: `Could not disconnect ${cloud.name}`,
    });

  return (
    <>
      <Section title={props.title ?? "Clouds"} description={cloudsDescription(props.rates)}>
        <Loaded resource={props.clouds} subject="clouds" onRetry={props.refetch}>
          {(list) => (
            <Show
              when={list().length > 0}
              fallback={
                <p class="text-sm text-muted-foreground">
                  This installation has no cloud providers. Servers of your own still work.
                </p>
              }
            >
              <ul class="divide-y divide-border/60 rounded-lg border border-border/60">
                <For each={list()}>
                  {(cloud) => (
                    <li class="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
                      <div class="flex min-w-0 items-start gap-3">
                        <CloudIcon class="mt-0.5 h-4 w-4 shrink-0 text-muted-foreground" />
                        <div class="min-w-0">
                          <div class="flex flex-wrap items-center gap-2 text-sm">
                            <span class="font-medium">{cloud.name}</span>
                            <Show when={cloud.connected} fallback={<Badge>Not connected</Badge>}>
                              <Badge tone="success">Connected</Badge>
                            </Show>
                            <Show when={cloud.managed}>
                              <Badge tone="info">Managed servers offered</Badge>
                            </Show>
                          </div>
                          <Show when={cloudSummary(cloud)}>
                            <p class="mt-0.5 text-xs text-muted-foreground">
                              {cloudSummary(cloud)}
                            </p>
                          </Show>
                        </div>
                      </div>
                      <Show when={props.manage}>
                        <div class="flex flex-wrap gap-2">
                          <Show
                            when={cloud.connected}
                            fallback={
                              <Button size="sm" onClick={() => setConnecting(cloud)}>
                                Connect
                              </Button>
                            }
                          >
                            <Button size="sm" variant="ghost" onClick={() => setConnecting(cloud)}>
                              Replace token
                            </Button>
                            <Button size="sm" variant="secondary" onClick={() => disconnect(cloud)}>
                              Disconnect
                            </Button>
                          </Show>
                        </div>
                      </Show>
                    </li>
                  )}
                </For>
              </ul>
              <Show when={!props.manage}>
                <p class="mt-3 text-xs text-muted-foreground">
                  Only people who manage compute can connect clouds.
                </p>
              </Show>
            </Show>
          )}
        </Loaded>
      </Section>

      <Show when={connecting()} keyed>
        {(cloud) => (
          <ConnectDialog
            cloud={cloud}
            rates={props.rates ?? null}
            onClose={() => setConnecting(null)}
            onConnected={props.refetch}
          />
        )}
      </Show>
      <Show when={confirmation()} keyed>
        {(c) => <ConfirmDialog confirmation={c} onClose={() => setConfirmation(null)} />}
      </Show>
    </>
  );
}
