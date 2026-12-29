import {
  A,
  api,
  can,
  idempotencyKey,
  me,
  problemMessage,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  DataTable,
  Dialog,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
  TabPanel,
  Tabs,
  toast,
} from "@ever-one/ui";
import ServerPlus from "lucide-solid/icons/server-plus";
import { createSignal, For, onCleanup, Show } from "solid-js";
import { type Confirmation, ConfirmDialog } from "../dialogs";
import {
  availableOrders,
  base,
  type Catalog,
  commitRequest,
  machineSizes,
  maxSeconds,
  type Order,
  paths,
  type Quote,
  quoteBody,
  type Rental,
  resourcePath,
  simulationEnabled,
  stopAction,
  timeBoundary,
  type Usage,
  usageView,
  usd,
} from "../rentals";
import { topics } from "../shared";

const titles = {
  vm: "New VM",
  runner: "New CI runner",
  snapshot: "Create snapshot",
  start: "Start VM",
  restore: "Restore as new VM",
};
const tabs = [
  { value: "vm", label: "Machines" },
  { value: "runner", label: "CI runners" },
  { value: "snapshot", label: "Snapshots" },
] as const;

function QuoteDialog(props: {
  catalog: Catalog;
  order: Order;
  close: () => void;
  saved: (kind: Rental["kind"]) => void;
}) {
  // Pin this selection through live list updates. The server verifies source generation at commit.
  const order = props.order;
  const catalog = props.catalog;
  const sizes = machineSizes(order, catalog.sizes);
  const snapshot = order.action === "snapshot";
  const disk = sizes.find((s) => s.id === order.source?.size)?.diskGiB ?? 1;
  const [size, setSize] = createSignal(sizes[0]?.id ?? "");
  const [seconds, setSeconds] = createSignal(snapshot ? 86400 : 600);
  const [gib, setGib] = createSignal(disk);
  const [repository, setRepository] = createSignal("");
  const [jobRef, setJobRef] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal("");
  const [quote, setQuote] = createSignal<Quote>();
  const [expired, setExpired] = createSignal(false);
  const [retry, setRetry] = createSignal(false);
  let expiry: ReturnType<typeof setTimeout> | undefined;
  let requestKey = "";
  const controller = new AbortController();
  onCleanup(() => {
    clearTimeout(expiry);
    controller.abort();
  });

  async function review(event: SubmitEvent) {
    event.preventDefault();
    if (busy() || quote()) return;
    setError("");
    setBusy(true);
    try {
      const body = quoteBody(catalog, order, {
        size: size(),
        seconds: seconds(),
        gib: gib(),
        repository: repository(),
        jobRef: jobRef(),
      });
      const result = await api.post<Quote>(`${base}/rentals/quote`, body, {
        signal: controller.signal,
      });
      if (controller.signal.aborted) return;
      const remaining = Date.parse(result.expiresAt) - Date.now();
      if (
        result.mode !== "simulation" ||
        result.currency !== "USD" ||
        !Number.isFinite(remaining) ||
        remaining <= 0
      ) {
        setError("This quote is unavailable or expired. Request a new quote.");
        return;
      }
      requestKey = "";
      setExpired(false);
      expiry = setTimeout(() => setExpired(true), remaining);
      setQuote(result);
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  }

  async function submit() {
    const current = quote();
    if (!current || busy() || !can("compute:manage")) return;
    if (!retry() && Date.parse(current.expiresAt) <= Date.now()) {
      setExpired(true);
      return;
    }
    setBusy(true);
    setError("");
    try {
      requestKey ||= idempotencyKey();
      const request = commitRequest(order, current, requestKey);
      const row = await api.post<Rental>(request.path, request.body, {
        idempotencyKey: requestKey,
        signal: controller.signal,
      });
      if (!controller.signal.aborted) props.saved(row.kind);
    } catch (e) {
      setError(problemMessage(e));
      setRetry(true);
    } finally {
      setBusy(false);
    }
  }

  function edit() {
    clearTimeout(expiry);
    setQuote(undefined);
    setRetry(false);
    setError("");
  }

  return (
    <Dialog
      open
      title={titles[order.action]}
      description={`Simulation in ${catalog.region}. No hardware is allocated or payment collected.`}
      onOpenChange={(open) => !open && !busy() && props.close()}
    >
      <form class="space-y-4" onSubmit={(e) => void review(e)}>
        <fieldset class="min-w-0 space-y-4" disabled={busy() || !!quote()}>
          <Show when={order.source}>
            {(source) => (
              <p class="break-all text-sm">
                {order.action === "restore" ? "Snapshot" : "VM"}{" "}
                <span class="font-mono text-xs">{source().id}</span>
              </p>
            )}
          </Show>
          <Show when={order.action === "runner"}>
            <Field label="Test repository" for="rental-repository">
              <Input
                id="rental-repository"
                required
                placeholder="owner/repository"
                maxlength={160}
                pattern="[A-Za-z0-9_\-]+/[A-Za-z0-9._\-]+"
                value={repository()}
                onInput={(e) => setRepository(e.currentTarget.value)}
              />
            </Field>
            <Field
              label="Test job reference"
              for="rental-job"
              hint="Use a unique identifier for this run"
            >
              <Input
                id="rental-job"
                required
                maxlength={128}
                pattern="[A-Za-z0-9._:\-]+"
                placeholder="job-42-1"
                value={jobRef()}
                onInput={(e) => setJobRef(e.currentTarget.value)}
              />
            </Field>
          </Show>
          <Show when={!snapshot}>
            <Field
              label="Machine size"
              for="rental-size"
              hint={order.action === "vm" ? `Image · ${catalog.imageId}` : undefined}
            >
              <NativeSelect
                id="rental-size"
                required
                value={size()}
                onChange={(e) => setSize(e.currentTarget.value)}
              >
                <For each={sizes}>
                  {(s) => (
                    <option value={s.id}>
                      {s.id} · {s.vcpu} vCPU · {s.memoryGiB} GiB RAM · {s.diskGiB} GiB disk
                    </option>
                  )}
                </For>
              </NativeSelect>
            </Field>
          </Show>
          <Show when={snapshot}>
            <Field
              label="Storage limit (GiB)"
              for="rental-gib"
              hint={`At least ${disk} GiB for this disk · ${usd(catalog.snapshotNanoUsdPerGiBSecond)} per GiB per second`}
            >
              <Input
                id="rental-gib"
                type="number"
                min={disk}
                max={4096}
                required
                value={gib()}
                onInput={(e) => setGib(e.currentTarget.valueAsNumber)}
              />
            </Field>
          </Show>
          <Field
            label={snapshot ? "Retention (seconds)" : "Duration (seconds)"}
            for="rental-seconds"
            hint={`1 to ${maxSeconds(order).toLocaleString()} seconds`}
          >
            <Input
              id="rental-seconds"
              type="number"
              min={1}
              max={maxSeconds(order)}
              required
              value={seconds()}
              onInput={(e) => setSeconds(e.currentTarget.valueAsNumber)}
            />
          </Field>
        </fieldset>
        <Show when={quote()}>
          {(q) => (
            <div
              class="space-y-2 border-t border-border pt-4 text-sm tabular-nums"
              aria-live="polite"
            >
              <p class="flex flex-wrap justify-between gap-2 font-medium">
                <span>Simulated maximum</span>
                <span>{usd(q().totalNanoUsd)} USD</span>
              </p>
              <p>
                {usd(q().nanoUsdPerSecond)} / second · {usd(q().nanoUsdPerSecond, 3600)} / hour
              </p>
              <p class="text-xs text-muted-foreground">
                {q().rateVersion} ·{" "}
                {expired() ? "Quote expired" : `Valid until ${formatDateTime(q().expiresAt)}`}
              </p>
            </div>
          )}
        </Show>
        <Show when={error()}>{(message) => <Alert tone="danger">{message()}</Alert>}</Show>
        <div class="flex flex-wrap justify-end gap-3">
          <Show
            when={quote()}
            fallback={
              <Button type="submit" loading={busy()}>
                Get quote
              </Button>
            }
          >
            <Button variant="secondary" disabled={busy()} onClick={edit}>
              Edit
            </Button>
            <Show when={can("compute:manage")}>
              <Button
                loading={busy()}
                disabled={expired() && !retry()}
                onClick={() => void submit()}
              >
                {retry() ? "Retry request" : titles[order.action]}
              </Button>
            </Show>
          </Show>
        </div>
      </form>
    </Dialog>
  );
}

async function inventory() {
  const catalog = await api.get<Catalog>(`${base}/rentals/catalog`);
  if (!simulationEnabled(catalog)) return { catalog, rows: [], usage: null };
  // Usage can be unavailable during an upgrade. Keep stop and cancel available.
  const [usage, ...pages] = await Promise.all([
    api
      .get<Usage>(`${base}/rentals/usage`)
      .then(usageView)
      .catch(() => null),
    ...Object.values(paths).map((path) => api.get<{ items: Rental[] }>(`${base}/${path}`)),
  ]);
  return { catalog, rows: pages.flatMap((page) => page.items), usage };
}

function UsageHistory(props: { usage: ReturnType<typeof usageView> }) {
  const names = { vm: "VM", runner: "CI runner", snapshot: "Snapshot" };
  return (
    <Show when={props.usage}>
      {(usage) => (
        <>
          <Show when={usage().periods.length > 0}>
            <div class="mb-6 space-y-3">
              <h3 class="text-sm font-medium">Monthly usage (UTC)</h3>
              <div class="tabular-nums">
                <DataTable
                  caption="Simulated usage in USD by UTC month, newest first"
                  rows={usage().periods}
                  rowKey={(row) => row.month}
                  columns={[
                    {
                      id: "month",
                      header: "Month",
                      card: "title",
                      cell: (row) => <time dateTime={row.month}>{row.month}</time>,
                    },
                    { id: "vm", header: "VMs", align: "right", cell: (row) => row.vm },
                    {
                      id: "runner",
                      header: "CI runners",
                      align: "right",
                      cell: (row) => row.runner,
                    },
                    {
                      id: "snapshot",
                      header: "Snapshots",
                      align: "right",
                      cell: (row) => row.snapshot,
                    },
                    {
                      id: "total",
                      header: "Total",
                      align: "right",
                      cell: (row) => <span class="font-medium">{row.total}</span>,
                    },
                    {
                      id: "remainder",
                      header: "Remainder",
                      align: "right",
                      cell: (row) => row.remainder,
                    },
                  ]}
                />
              </div>
              <p class="text-xs text-muted-foreground">
                Each total covers only that month's usage. After adding the previous remainder, the
                simulator carries any fraction of a cent into the next month.
              </p>
            </div>
            <h3 class="mb-2 text-sm font-medium">Usage intervals</h3>
          </Show>
          <p class="text-sm text-muted-foreground">
            Each VM restart opens a new interval. The simulator sets aside part of your budget for
            active intervals and releases any unused amount when they end.
          </p>
          <ul class="mt-4 divide-y divide-border" aria-label="Simulation intervals">
            <For
              each={usage().intervals}
              fallback={<li class="py-4 text-sm">No simulated usage yet</li>}
            >
              {(row) => (
                <li class="grid gap-3 py-4 text-sm tabular-nums sm:grid-cols-4 sm:gap-6">
                  <div class="space-y-1 break-all sm:col-span-2">
                    <p class="font-medium">
                      {names[row.kind]} · {row.id}
                    </p>
                    <p class="text-xs text-muted-foreground">Operation {row.operationId}</p>
                  </div>
                  <div class="space-y-1 text-xs text-muted-foreground">
                    <p>Started {formatDateTime(row.startedAt)}</p>
                    <p>
                      {row.endedAt
                        ? `Ended ${formatDateTime(row.endedAt)}`
                        : `Until ${formatDateTime(row.deadline)}`}
                    </p>
                  </div>
                  <div class="space-y-1 sm:text-right">
                    <p>
                      {usd(row.accruedNanoUsd)} · {row.billedSeconds} s
                    </p>
                    <p class="text-xs text-muted-foreground">Held {usd(row.heldNanoUsd)}</p>
                  </div>
                </li>
              )}
            </For>
          </ul>
        </>
      )}
    </Show>
  );
}

function TeamRentals() {
  const [data, { refetch }] = useLiveQuery(inventory, topics);
  const [tab, setTab] = createSignal("vm");
  const [order, setOrder] = createSignal<Order>();
  const [confirmation, setConfirmation] = createSignal<Confirmation>();
  const manage = () => can("compute:manage");
  const timer = setInterval(() => {
    if (
      document.visibilityState === "visible" &&
      !data.loading &&
      !data.error &&
      data()?.rows.some((row) => timeBoundary(row)?.active)
    )
      refetch();
  }, 15_000);
  onCleanup(() => clearInterval(timer));

  function stop(row: Rental, action: "stop" | "cancel") {
    const key = idempotencyKey();
    const label = action === "stop" ? "Stop VM" : "Cancel runner";
    setConfirmation({
      title: `${label}?`,
      description: `End simulated usage for ${row.id}. No real resources are affected.`,
      action: label,
      failure: "Could not end the simulation",
      run: async () => {
        await api.post(
          `${resourcePath(row)}/${action}`,
          { requestKey: key },
          { idempotencyKey: key },
        );
        refetch();
      },
    });
  }

  return (
    <Loaded resource={data} subject="rentals" onRetry={refetch}>
      {(view) => (
        <Show
          when={simulationEnabled(view().catalog)}
          fallback={
            <Section title="Rental simulation unavailable">
              <p class="text-sm text-muted-foreground">
                This installation has no active simulator. You can still manage{" "}
                <A class="text-primary hover:underline" href="/infrastructure/servers">
                  your servers
                </A>
                .
              </p>
            </Section>
          }
        >
          <Section
            title="Team simulations"
            class="mb-6 max-sm:[&_[role=tablist]]:grid max-sm:[&_[role=tablist]]:grid-cols-2"
            actions={
              <Button variant="secondary" size="sm" loading={data.loading} onClick={refetch}>
                Refresh
              </Button>
            }
          >
            <Show when={!manage()}>
              <p class="mb-4 text-sm text-muted-foreground">
                You can view quotes. A team member with compute management access can run
                simulations.
              </p>
            </Show>
            <Show
              when={view().usage}
              fallback={
                <p class="mb-4 text-sm text-muted-foreground">
                  Simulation usage is unavailable. Refresh to try again.
                </p>
              }
            >
              {(usage) => (
                <div class="mb-6 space-y-3">
                  <dl class="grid gap-2 sm:grid-cols-3 sm:gap-4">
                    <For each={usage().totals}>
                      {(total) => (
                        <div class="flex flex-wrap justify-between gap-1 sm:flex-col">
                          <dt class="text-sm text-muted-foreground">{total.label}</dt>
                          <dd class="font-medium tabular-nums">{total.value}</dd>
                        </div>
                      )}
                    </For>
                  </dl>
                  <p class="text-xs text-muted-foreground tabular-nums">
                    Simulation budget {usage().limit} USD · Updated {formatDateTime(usage().asOf)}
                  </p>
                </div>
              )}
            </Show>
            <Tabs
              value={tab()}
              onChange={setTab}
              tabs={[...tabs, { value: "usage", label: "Usage" }]}
            >
              <For each={tabs}>
                {({ value, label }) => (
                  <TabPanel value={value} class="mt-4">
                    <div class="mb-4 flex flex-wrap items-center justify-between gap-3">
                      <p class="text-sm text-muted-foreground">
                        {value === "snapshot"
                          ? "To capture a simulated disk, choose Create snapshot on a VM."
                          : value === "runner"
                            ? "Use a test job reference. No workflow runs."
                            : "Stop and restart a VM or capture its disk for a restore."}
                      </p>
                      <Show when={value !== "snapshot"}>
                        <Button
                          onClick={() => setOrder({ action: value === "runner" ? "runner" : "vm" })}
                        >
                          {value === "runner" ? titles.runner : titles.vm}
                        </Button>
                      </Show>
                    </div>
                    <ul class="divide-y divide-border">
                      <For
                        each={view().rows.filter((row) => row.kind === value)}
                        fallback={
                          <li class="py-4 text-sm text-muted-foreground">
                            No simulated {label.toLowerCase()} yet
                          </li>
                        }
                      >
                        {(row) => (
                          <li class="flex flex-wrap items-center justify-between gap-4 py-4 text-sm">
                            <div class="min-w-0 space-y-1">
                              <p class="break-all font-medium">
                                {row.id} · {row.state}
                              </p>
                              <p class="break-all text-xs text-muted-foreground">
                                {row.repository ?? row.sourceId ?? view().catalog.imageId} ·{" "}
                                {row.gib ? `${row.gib} GiB` : row.size}
                              </p>
                              <p class="break-all text-xs text-muted-foreground">
                                Operation {row.operationId}
                              </p>
                            </div>
                            <div class="space-y-1 tabular-nums sm:ml-auto sm:text-right">
                              <p>
                                {usd(row.accruedNanoUsd)} · {row.billedSeconds} / {row.seconds} s
                              </p>
                              <Show when={timeBoundary(row)}>
                                {(boundary) => (
                                  <p class="text-xs text-muted-foreground">
                                    {boundary().label} {formatDateTime(boundary().at)}
                                  </p>
                                )}
                              </Show>
                            </div>
                            <div class="flex flex-wrap gap-2">
                              <For each={availableOrders(row)}>
                                {(next) => (
                                  <Button
                                    size="sm"
                                    variant="secondary"
                                    onClick={() => setOrder(next)}
                                  >
                                    {titles[next.action]}
                                  </Button>
                                )}
                              </For>
                              <Show when={manage() && stopAction(row)}>
                                {(action) => (
                                  <Button
                                    size="sm"
                                    variant="secondary"
                                    onClick={() => stop(row, action())}
                                  >
                                    {action() === "stop" ? "Stop VM" : "Cancel runner"}
                                  </Button>
                                )}
                              </Show>
                            </div>
                          </li>
                        )}
                      </For>
                    </ul>
                  </TabPanel>
                )}
              </For>
              <TabPanel value="usage" class="mt-4">
                <UsageHistory usage={view().usage} />
              </TabPanel>
            </Tabs>
          </Section>
          <Show when={order()} keyed>
            {(current) => (
              <QuoteDialog
                order={current}
                catalog={view().catalog}
                close={() => setOrder(undefined)}
                saved={(kind) => {
                  setOrder(undefined);
                  setTab(kind);
                  refetch();
                  toast("Simulation updated", { tone: "success" });
                }}
              />
            )}
          </Show>
          <Show when={manage() && confirmation()} keyed>
            {(decision) => (
              <ConfirmDialog confirmation={decision} onClose={() => setConfirmation(undefined)} />
            )}
          </Show>
        </Show>
      )}
    </Loaded>
  );
}

export default function Rentals() {
  return (
    <>
      <PageHeader
        title="Rentals"
        docs="platform/rentals"
        icon={<ServerPlus class="h-4 w-4" />}
        description="Simulate VMs, CI runners and disk snapshots. No machines are provisioned and no charges apply."
      />
      <Show when={me()?.workspace.id} keyed>
        {(_workspaceId) => <TeamRentals />}
      </Show>
    </>
  );
}
