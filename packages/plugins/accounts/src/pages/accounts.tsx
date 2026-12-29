/**
 * Infrastructure → Connected accounts (spec 081 §7.1): the team's connections, each with its
 * provider, family, state, last scan and the number of things found, a link to what it holds (its
 * Found page), and Connect and Disconnect. Live on `accounts:<workspace>` and, for the scans,
 * `discovery:<workspace>`.
 */
import { A, can, me, useLiveQuery, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Button,
  buttonVariants,
  type Column,
  DataTable,
  EmptyState,
  Loaded,
  type MenuItem,
  PageHeader,
  StatusChip,
} from "@ever-one/ui";
import Cable from "lucide-solid/icons/cable";
import { createResource, createSignal, Show } from "solid-js";
import { accounts } from "../api";
import { ConnectDialog } from "../connect-dialog";
import { InventoryPreview } from "../inventory-preview";
import {
  type Connection,
  FAMILIES,
  foundHref,
  listAdvice,
  mayDisconnect,
  type PlaceSummary,
  providerTitle,
  scanWords,
  stateView,
} from "../model";
import { Disconnect, READ_ONLY, useNow } from "../parts";

interface Row {
  connection: Connection;
  /** Its place at discovery; `null` when it was never scanned. */
  place: PlaceSummary | null;
  /** Whether discovery could be read: if not, its scan is unknown, not "never" (a dash). */
  scans: boolean;
}

const familyTitle = (id: string) => FAMILIES.find((f) => f.id === id)?.title ?? (id || "—");

export default function AccountsPage() {
  const [search, setSearch] = useSearchParams<{ connect?: string }>();
  // A scan's end is told on discovery's topic, a connection's change on the accounts one. The
  // server refuses a whole stream for one topic the member may not follow, so discovery's is asked
  // for only with `discovery:read`.
  const topics = () => {
    const workspace = me()?.workspace.id;
    if (!workspace) return [];
    return [`accounts:${workspace}`, ...(can("discovery:read") ? [`discovery:${workspace}`] : [])];
  };
  // The list's "3 minutes ago" moves on while the page stays open.
  const [now, touch] = useNow();
  const [rows, { refetch }] = useLiveQuery(async (): Promise<Row[]> => {
    const [list, places] = await Promise.all([accounts.list(), accounts.places()]);
    touch();
    return list.map((connection) => ({
      connection,
      place: places?.get(`${connection.sourceKind}/${connection.id}`) ?? null,
      scans: places !== null,
    }));
  }, topics);
  // A failed read is shown in the dialog with "Try again", never as "no provider".
  const [providers, { refetch: readProviders }] = createResource(
    () => me()?.workspace.id,
    () => accounts.providers(),
  );
  const providerList = () => (providers.error ? [] : (providers.latest?.providers ?? []));
  const [leaving, setLeaving] = createSignal<Connection | null>(null);
  const mayConnect = () => can("accounts:connect");
  const previewWorkspace = () =>
    mayConnect() &&
    !providers.loading &&
    !providers.error &&
    providers.latest?.hetznerPreview &&
    me()?.workspace.id;
  // `?connect=1` (a link, the command palette) opens the dialog only for who may connect.
  const connecting = () => search.connect === "1" && mayConnect();
  const setConnecting = (open: boolean) => setSearch({ connect: open ? "1" : undefined });

  const columns: Column<Row>[] = [
    {
      id: "name",
      header: "Account",
      card: "title",
      sortBy: (r) => r.connection.name.toLowerCase(),
      cell: (r) => (
        <A
          href={foundHref(r.connection)}
          class="font-medium text-foreground underline-offset-4 hover:underline"
        >
          {r.connection.name || r.connection.externalName || r.connection.id}
        </A>
      ),
    },
    {
      id: "provider",
      header: "Provider",
      sortBy: (r) => r.connection.provider,
      cell: (r) => (
        <span>
          {providerTitle(r.connection.provider, providerList())}
          <span class="text-muted-foreground"> · {familyTitle(r.connection.family)}</span>
        </span>
      ),
    },
    {
      id: "state",
      header: "State",
      sortBy: (r) => r.connection.state,
      cell: (r) => {
        const view = stateView(r.connection.state);
        const advice = listAdvice(r.connection);
        return (
          <div class="space-y-1">
            <StatusChip tone={view.tone} label={view.label} icon={view.icon} />
            <Show when={advice}>
              <p class="max-w-xs text-xs text-muted-foreground">{advice}</p>
            </Show>
          </div>
        );
      },
    },
    {
      id: "scan",
      header: "Last scan",
      sortBy: (r) => r.place?.lastScan ?? "",
      sortFirst: "desc",
      cell: (r) => (
        <span class="text-muted-foreground">{r.scans ? scanWords(r.place, now()) : "—"}</span>
      ),
    },
    {
      id: "items",
      header: "Found",
      align: "right",
      sortBy: (r) => r.place?.items ?? -1,
      cell: (r) => <span class="tabular-nums">{r.place?.items ?? "—"}</span>,
    },
  ];

  const menu = (r: Row): MenuItem[] => {
    const items: MenuItem[] = [{ label: "See what it holds", href: foundHref(r.connection) }];
    // A disconnected connection is listed only while its credential could not be erased: the server
    // refuses to disconnect it again.
    if (mayConnect() && mayDisconnect(r.connection)) {
      items.push({
        label: "Disconnect",
        danger: true,
        separatorBefore: true,
        onSelect: () => setLeaving(r.connection),
      });
    }
    return items;
  };

  return (
    <div>
      <PageHeader
        title="Connected accounts"
        description="Accounts at cloud providers and other platforms, read with a read-only credential: see what they hold, adopt their servers, import their projects."
        icon={<Cable class="h-5 w-5" />}
        local="ever-one accounts list"
        docs="platform/connected-accounts"
        actions={
          <div class="flex flex-wrap gap-2">
            <Show when={previewWorkspace()} keyed>
              {(_workspace) => <InventoryPreview />}
            </Show>
            <Show when={can("accounts:import")}>
              <A href="/accounts/imports/new" class={buttonVariants({ variant: "secondary" })}>
                Import a file
              </A>
            </Show>
            <Show when={mayConnect()}>
              <Button onClick={() => setConnecting(true)}>Connect an account</Button>
            </Show>
          </div>
        }
      />
      <Loaded resource={rows} subject="the connected accounts" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().length > 0}
            fallback={
              <EmptyState
                icon={<Cable class="h-5 w-5" />}
                title="Connect an account"
                description="One lists what it holds and changes nothing there."
                local="ever-one accounts connect <provider> --token-stdin"
                docs={{ page: "platform/connected-accounts" }}
                action={
                  <Show when={mayConnect()}>
                    <Button onClick={() => setConnecting(true)}>Connect an account</Button>
                  </Show>
                }
              />
            }
          >
            <DataTable
              rows={list()}
              columns={columns}
              caption="Connected accounts"
              rowKey={(r) => r.connection.id}
              rowName={(r) => r.connection.name || r.connection.id}
              rowMenu={menu}
            />
            <p class="mt-3 text-xs text-muted-foreground">{READ_ONLY}</p>
          </Show>
        )}
      </Loaded>
      <ConnectDialog
        open={connecting()}
        providers={providerList()}
        providersLoading={providers.loading}
        providersError={providers.error}
        onRetryProviders={() => void readProviders()}
        onOpenChange={setConnecting}
        onConnected={() => refetch()}
      />
      <Disconnect
        connection={leaving()}
        onOpenChange={(open) => {
          if (!open) setLeaving(null);
        }}
        onDone={() => {
          setLeaving(null);
          refetch();
        }}
      />
    </div>
  );
}
