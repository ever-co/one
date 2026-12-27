import { A, api, problemMessage, useNavigate } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  type Column,
  cn,
  DataTable,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  type MenuItem,
  NativeSelect,
  Section,
  toast,
} from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import KeyRound from "lucide-solid/icons/key-round";
import Plus from "lucide-solid/icons/plus";
import ServerIcon from "lucide-solid/icons/server";
import Trash from "lucide-solid/icons/trash";
import { batch, createSignal, For, Show, untrack } from "solid-js";
import { type Confirmation, ConfirmDialog, RefusalAlert, type Shown, TokenDialog } from "./dialogs";
import {
  asServerName,
  type ByoRates,
  type Cloud,
  createBody,
  defaultRegion,
  defaultSize,
  hostname,
  kindsOffered,
  kindView,
  machine,
  NAME_MAX,
  placement,
  priceNote,
  providersFor,
  regionLabel,
  removeNote,
  type Server,
  type ServerKind,
  type ServerToken,
  seen,
  serverHref,
  serverNameError,
  sizeLabel,
  statusView,
  type Tone,
} from "./model";
import type { ServersData } from "./shared";

const serverPath = (id: string) => `/v1/compute/servers/${encodeURIComponent(id)}`;

const DOT: Partial<Record<Tone, string>> = {
  success: "bg-success",
  warning: "bg-warning animate-pulse",
};

/** Online green, waiting amber, offline grey. */
export function StatusDot(props: { status: string }) {
  return (
    <span
      class={cn(
        "inline-block h-2 w-2 shrink-0 rounded-full",
        DOT[statusView(props.status).tone] ?? "bg-subtle-foreground",
      )}
      aria-hidden="true"
    />
  );
}

// ── add a server ────────────────────────────────────────────────────────────

/**
 * Names a server and says where it runs: on a machine of the team's (always), managed on this
 * installation's cloud account (when one is offered), or in the team's connected cloud. The token
 * comes back once, and the caller shows it.
 */
function AddServerDialog(props: {
  clouds: Cloud[];
  /** Billing's BYO rates (`null` without billing: no fee is shown). */
  rates: ByoRates | null;
  onClose: () => void;
  onCreated: (shown: Shown) => void;
}) {
  // What the installation offers when the dialog opens; a live refresh doesn't reset the form.
  const clouds = untrack(() => props.clouds);
  const kinds = kindsOffered(clouds);
  const [name, setName] = createSignal("");
  const [touched, setTouched] = createSignal(false);
  const [kind, setKind] = createSignal<ServerKind>("byo");
  const [provider, setProvider] = createSignal("");
  const [size, setSize] = createSignal("");
  const [region, setRegion] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<unknown>(null);
  const providers = () => providersFor(kind(), clouds);
  const cloud = () => providers().find((c) => c.id === provider());
  const nameError = () => (touched() ? serverNameError(name()) : null);
  const price = () => {
    const c = cloud();
    return c
      ? priceNote(
          kind(),
          c,
          c.sizes.find((s) => s.key === size()),
          props.rates,
        )
      : "";
  };

  const chooseCloud = (next: Cloud | undefined) =>
    batch(() => {
      setProvider(next?.id ?? "");
      setSize(next ? defaultSize(next) : "");
      setRegion(next ? defaultRegion(next) : "");
    });
  const pickKind = (next: ServerKind) => {
    setKind(next);
    setError(null);
    chooseCloud(providersFor(next, clouds)[0]);
  };

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setTouched(true);
    setError(null);
    if (serverNameError(name())) return;
    const form = {
      name: name(),
      kind: kind(),
      provider: provider(),
      size: size(),
      region: region(),
    };
    setBusy(true);
    try {
      const created = await api.post<ServerToken>("/v1/compute/servers", createBody(form));
      const added = form.name.trim();
      props.onCreated({
        title: form.kind === "byo" ? `${added} added: start its agent` : `${added} is on its way`,
        kind: form.kind,
        token: created.token,
        install: created.install,
        created: true,
        server: created.id,
      });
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
      title="Add a server"
      description="It runs the Ever One agent and can be picked as a runner. You get its agent token once, next."
      class="max-w-xl"
    >
      <form class="space-y-4" onSubmit={submit} novalidate>
        <Show when={error()}>
          {(e) => (
            <RefusalAlert
              error={e()}
              title="Not added"
              notConfigured="This installation has no cloud account for managed servers. Add a machine of your own instead, or connect your own cloud."
            />
          )}
        </Show>
        <Field
          label="Name"
          for="server-name"
          hint={`Lowercase letters, digits and hyphens, up to ${NAME_MAX}.`}
          error={nameError()}
        >
          <Input
            id="server-name"
            required
            autocomplete="off"
            spellcheck={false}
            placeholder="build-box-1"
            maxLength={NAME_MAX}
            value={name()}
            aria-invalid={nameError() !== null}
            onInput={(e) => setName(asServerName(e.currentTarget.value))}
            onBlur={() => setTouched(name() !== "")}
          />
        </Field>
        <Show when={kinds.length > 1}>
          <fieldset>
            <legend class="mb-2 text-xs font-medium">Where it runs</legend>
            <div class={cn("grid gap-2", kinds.length > 2 ? "sm:grid-cols-3" : "sm:grid-cols-2")}>
              <For each={kinds}>
                {(k) => (
                  <label
                    class={cn(
                      "flex cursor-pointer flex-col gap-1 rounded-lg border p-3 text-sm transition-colors",
                      kind() === k
                        ? "border-primary ring-1 ring-primary/30"
                        : "border-border hover:border-border-strong",
                    )}
                  >
                    <span class="flex items-center gap-2 font-medium">
                      <input
                        type="radio"
                        name="server-kind"
                        value={k}
                        checked={kind() === k}
                        onChange={() => pickKind(k)}
                      />
                      {kindView(k).title}
                    </span>
                    <span class="text-xs text-muted-foreground">
                      {kindView(k, props.rates).description}
                    </span>
                  </label>
                )}
              </For>
            </div>
          </fieldset>
        </Show>
        <Show when={kind() !== "byo" && cloud()}>
          {(c) => (
            <div class="grid gap-4 sm:grid-cols-[minmax(0,3fr)_minmax(0,2fr)]">
              <Show when={providers().length > 1}>
                <div class="sm:col-span-2">
                  <Field label="Cloud" for="server-provider">
                    <NativeSelect
                      id="server-provider"
                      onChange={(e) =>
                        chooseCloud(providers().find((p) => p.id === e.currentTarget.value))
                      }
                    >
                      <For each={providers()}>
                        {(p) => (
                          <option value={p.id} selected={p.id === provider()}>
                            {p.name}
                          </option>
                        )}
                      </For>
                    </NativeSelect>
                  </Field>
                </div>
              </Show>
              <Field label="Size" for="server-size" hint={price() || undefined}>
                <NativeSelect id="server-size" onChange={(e) => setSize(e.currentTarget.value)}>
                  <For each={c().sizes}>
                    {(s) => (
                      <option value={s.key} selected={s.key === size()}>
                        {sizeLabel(s)}
                      </option>
                    )}
                  </For>
                </NativeSelect>
              </Field>
              <Field label="Region" for="server-region">
                <NativeSelect id="server-region" onChange={(e) => setRegion(e.currentTarget.value)}>
                  <For each={c().regions}>
                    {(r) => (
                      <option value={r.key} selected={r.key === region()}>
                        {regionLabel(r)}
                      </option>
                    )}
                  </For>
                </NativeSelect>
              </Field>
            </div>
          )}
        </Show>
        <Show when={kinds.length === 1 && clouds.length > 0}>
          <p class="text-xs text-muted-foreground">
            To create servers in a cloud instead, connect your account under Clouds.
          </p>
        </Show>
        <div class="flex justify-end gap-3">
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            {kind() === "byo" ? "Add server" : "Create server"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

// ── the list ────────────────────────────────────────────────────────────────

/** The columns of the servers table; the row's actions are its menu. */
function serverColumns(ctx: {
  now: () => number;
  clouds: () => Cloud[];
  teamRunner: () => string | null;
}): Column<Server>[] {
  return [
    {
      id: "server",
      header: "Server",
      card: "title",
      class: "min-w-56",
      sortBy: (s) => s.name,
      cell: (s) => {
        const where = placement(s, ctx.clouds());
        return (
          <>
            <div class="flex flex-wrap items-center gap-2">
              <StatusDot status={s.status} />
              <A
                href={serverHref(s.id)}
                class="font-mono text-sm font-medium hover:text-primary hover:underline"
              >
                {s.name}
              </A>
              <Badge tone={kindView(s.kind).tone}>{kindView(s.kind).label}</Badge>
              <Show when={ctx.teamRunner() === s.runner}>
                <Badge tone="primary">Team runner</Badge>
              </Show>
            </div>
            <p class="mt-0.5 text-muted-foreground">
              {statusView(s.status).label}
              <Show when={where}> · {where}</Show>
              <Show when={s.ipv4}>
                {" · "}
                <span class="font-mono">{s.ipv4}</span>
              </Show>
            </p>
          </>
        );
      },
    },
    {
      id: "machine",
      header: "Machine",
      class: "text-muted-foreground",
      sortBy: (s) => machine(s.info) ?? "",
      cell: (s) => (
        <>
          <Show
            when={machine(s.info)}
            fallback={s.status === "pending" ? "Not connected yet" : "Nothing reported"}
          >
            {(about) => <span class="text-foreground">{about()}</span>}
          </Show>
          <Show when={hostname(s.info)}>{(h) => <span class="block font-mono">{h()}</span>}</Show>
        </>
      ),
    },
    {
      id: "seen",
      header: "Last seen",
      class: "whitespace-nowrap text-muted-foreground",
      sortBy: (s) => (s.last_seen_at ? Date.parse(s.last_seen_at) : null),
      sortFirst: "desc",
      cell: (s) => (
        <span
          title={
            s.last_seen_at
              ? formatDateTime(s.last_seen_at)
              : `Added ${formatDateTime(s.created_at)}`
          }
        >
          {seen(s.last_seen_at, ctx.now())}
        </span>
      ),
    },
  ];
}

/**
 * What can be done to a server (make it the team's runner, rotate its token, remove it) and the
 * dialogs that do it: the servers list and a server's page share them. Render `dialogs` once.
 */
export function useServerActions(opts: {
  clouds: () => Cloud[];
  /** The runner the team chose, if it chose one. */
  teamRunner: () => string | null;
  /** The servers may have changed: read them again. */
  refetch: () => void;
  /** The team's runner may have changed: re-read it. */
  onRunnerChanged: () => void;
  /** After a server is removed (its page goes back to the list). */
  onRemoved?: (server: Server) => void;
}) {
  const [shown, setShown] = createSignal<Shown | null>(null);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);
  const [using, setUsing] = createSignal<string | null>(null);
  const cloudName = (provider: string | null) =>
    opts.clouds().find((c) => c.id === provider)?.name ?? provider ?? undefined;

  const use = async (server: Server) => {
    setUsing(server.id);
    try {
      await api.put("/v1/compute", { runner: server.runner });
      toast(`Team runner: ${server.name}`, {
        description:
          server.status === "online"
            ? "Projects without a runner of their own now use it."
            : "Work can't start on it until its agent connects.",
        tone: "success",
      });
      opts.onRunnerChanged();
    } catch (error) {
      toast("Could not change the runner", { description: problemMessage(error), tone: "danger" });
    } finally {
      setUsing(null);
    }
  };

  const rotate = (server: Server) =>
    setConfirmation({
      title: `Rotate the token of ${server.name}?`,
      description:
        server.kind === "managed"
          ? "The current token stops working at once. A managed server runs its agent with the token it booted with, so it stays offline until its agent is restarted with the new one."
          : "The current token stops working at once: the agent disconnects until it is restarted with the new one.",
      action: "Rotate token",
      destructive: true,
      run: async () => {
        const fresh = await api.post<ServerToken>(`${serverPath(server.id)}/token`);
        setShown({
          title: `New token for ${server.name}`,
          kind: server.kind,
          token: fresh.token,
          install: fresh.install,
          created: false,
        });
        opts.refetch();
      },
      failure: "Could not rotate the token",
    });

  const remove = (server: Server) =>
    setConfirmation({
      title: `Remove ${server.name}?`,
      description: removeNote(server, {
        cloudName: cloudName(server.provider),
        teamRunner: opts.teamRunner() === server.runner,
      }),
      action: "Remove server",
      destructive: true,
      run: async () => {
        await api.delete(serverPath(server.id));
        toast(`${server.name} removed`);
        opts.refetch();
        opts.onRunnerChanged();
        opts.onRemoved?.(server);
      },
      failure: `Could not remove ${server.name}`,
    });

  /** The actions as menu items; `open` adds "Open" first (the list's rows). */
  const menu = (server: Server, open?: () => void): MenuItem[] => [
    ...(open ? [{ label: "Open", onSelect: open }] : []),
    ...(opts.teamRunner() === server.runner
      ? []
      : [
          {
            label: using() === server.id ? "Switching the team runner…" : "Use as team runner",
            icon: <Check class="h-4 w-4" />,
            onSelect: () => {
              if (!using()) void use(server);
            },
          },
        ]),
    {
      label: "Rotate token",
      icon: <KeyRound class="h-4 w-4" />,
      onSelect: () => rotate(server),
    },
    {
      label: "Remove",
      icon: <Trash class="h-4 w-4" />,
      danger: true,
      separatorBefore: true,
      onSelect: () => remove(server),
    },
  ];

  const dialogs = (
    <>
      <Show when={confirmation()} keyed>
        {(c) => <ConfirmDialog confirmation={c} onClose={() => setConfirmation(null)} />}
      </Show>
      <Show when={shown()} keyed>
        {(t) => <TokenDialog shown={t} onClose={() => setShown(null)} />}
      </Show>
    </>
  );

  return { use, rotate, remove, using, menu, showToken: setShown, dialogs };
}

/**
 * The team's servers: each runs the Ever One agent and is a runner (`byo:<id>`). Live, and
 * re-read every 30 s while open, because "online" is time-based. A server's name opens its page.
 */
export function ServersSection(props: {
  /** The section's heading (default "Servers"). */
  title?: string;
  /** The section's description (default: what servers are). */
  description?: string;
  data: ServersData;
  clouds: Cloud[];
  /** The runner the team chose, if it chose one. */
  teamRunner: string | null;
  manage: boolean;
  /** Billing's BYO rates (`null` without billing: no fee is shown). */
  rates?: ByoRates | null;
  /** The team's runner may have changed: re-read it. */
  onRunnerChanged: () => void;
}) {
  const navigate = useNavigate();
  const [adding, setAdding] = createSignal(false);
  const actions = useServerActions({
    clouds: () => props.clouds,
    teamRunner: () => props.teamRunner,
    refetch: () => props.data.refetch(),
    onRunnerChanged: () => props.onRunnerChanged(),
  });
  const open = (server: Server) => () => navigate(serverHref(server.id));
  const menu = (server: Server) => actions.menu(server, open(server));
  const openOnly = (server: Server): MenuItem[] => [{ label: "Open", onSelect: open(server) }];
  const columns = serverColumns({
    now: () => props.data.now(),
    clouds: () => props.clouds,
    teamRunner: () => props.teamRunner,
  });

  const addButton = () => (
    <Button size="sm" onClick={() => setAdding(true)}>
      <Plus class="h-4 w-4" /> Add server
    </Button>
  );

  return (
    <>
      <Section
        title={props.title ?? "Servers"}
        description={
          props.description ??
          "Machines this team's work runs on: your own, managed ones, or ones in your cloud. Each runs the Ever One agent and can be picked as a runner."
        }
        actions={<Show when={props.manage && props.data.list().length > 0}>{addButton()}</Show>}
      >
        <Loaded resource={props.data.servers} subject="servers" onRetry={props.data.refetch}>
          {(rows) => (
            <Show
              when={rows().length > 0}
              fallback={
                <EmptyState
                  class="py-8"
                  icon={<ServerIcon class="h-5 w-5" />}
                  title="No servers yet"
                  description={
                    props.manage
                      ? "Add a machine of yours, install the agent with one command, and pick it as a runner."
                      : "A team admin can add servers for this team's work."
                  }
                  action={<Show when={props.manage}>{addButton()}</Show>}
                />
              }
            >
              {/* Keyed by id: the 30 s re-read updates rows in place (an open menu stays open). */}
              <DataTable
                rows={rows()}
                columns={columns}
                caption="Servers"
                rowKey={(s) => s.id}
                rowName={(s) => s.name}
                rowMenu={props.manage ? menu : openOnly}
              />
            </Show>
          )}
        </Loaded>
      </Section>

      <Show when={adding()}>
        <AddServerDialog
          clouds={props.clouds}
          rates={props.rates ?? null}
          onClose={() => setAdding(false)}
          onCreated={(created) => {
            setAdding(false);
            actions.showToken(created);
            props.data.refetch();
            props.onRunnerChanged();
          }}
        />
      </Show>
      {actions.dialogs}
    </>
  );
}
