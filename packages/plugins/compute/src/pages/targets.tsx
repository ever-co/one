import { A, api, can, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
  StatusChip,
  Table,
  TabPanel,
  Tabs,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Server from "lucide-solid/icons/server";
import { createEffect, createMemo, createSignal, For, on, Show } from "solid-js";
import { type Confirmation, ConfirmDialog } from "../dialogs";
import { serverHref, statusTone } from "../model";
import { topics } from "../shared";
import {
  capabilityLines,
  formOf,
  healthView,
  ISOLATION_LEVELS,
  isolationLabel,
  kindLabel,
  labelList,
  type PolicyForm,
  type PolicyView,
  policyBody,
  policyLines,
  type Target,
  where,
} from "../targets";

const q = encodeURIComponent;

// ── one target ──────────────────────────────────────────────────────────────

function TargetDialog(props: {
  target: Target;
  manage: boolean;
  onClose: () => void;
  onRemove: (target: Target) => void;
}) {
  const t = () => props.target;
  const health = () => healthView(t().health);
  // A server's target goes with its server; an offered one is not the team's to remove.
  const removable = () => props.manage && t().scope === "workspace" && t().kind !== "node";
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={t().name}
      description={`${kindLabel(t().kind)} · ${t().scope === "platform" ? "offered to this team" : "this team's own"}`}
      footer={
        <>
          <Show when={removable()}>
            <Button variant="destructive" onClick={() => props.onRemove(t())}>
              Remove
            </Button>
          </Show>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Close
          </Button>
        </>
      }
    >
      <div class="space-y-4 text-sm">
        <div class="flex flex-wrap items-center gap-2">
          <StatusChip tone={statusTone(health().tone)} label={health().label} />
          <Show when={t().health_at}>
            {(at) => (
              <span class="text-xs text-muted-foreground">since {formatDateTime(at())}</span>
            )}
          </Show>
          <Show when={t().offer?.isolation_level}>
            {(level) => <Badge tone="info">{isolationLabel(level())}</Badge>}
          </Show>
          <Show when={t().offer?.dedicated}>
            <Badge tone="primary">Dedicated to this team</Badge>
          </Show>
        </div>
        <p class="font-mono text-xs text-muted-foreground">{t().id}</p>
        <Show when={t().kind === "node"}>
          <p class="text-muted-foreground">
            This target is one of the team's servers. It is added and removed with the server, on
            the{" "}
            <A
              href={t().server ? serverHref(t().server ?? "") : "/infrastructure/servers"}
              class="underline"
            >
              server's page
            </A>
            .
          </p>
        </Show>
        <dl class="grid grid-cols-[minmax(0,12rem)_1fr] gap-x-4 gap-y-1">
          <For each={capabilityLines(t().capabilities)}>
            {(line) => (
              <>
                <dt class="text-muted-foreground">{line.label}</dt>
                <dd>{line.value}</dd>
              </>
            )}
          </For>
        </dl>
        <Show when={labelList(t().labels).length > 0}>
          <div class="flex flex-wrap gap-1">
            <For each={labelList(t().labels)}>{(l) => <Badge>{l}</Badge>}</For>
          </div>
        </Show>
      </div>
    </Dialog>
  );
}

function TargetsTable(props: {
  targets: Target[];
  empty: { title: string; description: string };
  onOpen: (target: Target) => void;
}) {
  return (
    <Show
      when={props.targets.length > 0}
      fallback={
        <EmptyState class="py-8" title={props.empty.title} description={props.empty.description} />
      }
    >
      <Table>
        <THead>
          <tr>
            <Th>Target</Th>
            <Th>Kind</Th>
            <Th>Health</Th>
            <Th>Where</Th>
            <Th>Labels</Th>
          </tr>
        </THead>
        <tbody>
          <For each={props.targets}>
            {(t) => (
              <Tr>
                <Td>
                  <button
                    type="button"
                    class="font-medium hover:text-primary hover:underline"
                    onClick={() => props.onOpen(t)}
                  >
                    {t.name}
                  </button>
                </Td>
                <Td>{kindLabel(t.kind)}</Td>
                <Td>
                  <StatusChip
                    tone={statusTone(healthView(t.health).tone)}
                    label={healthView(t.health).label}
                  />
                </Td>
                <Td>{where(t)}</Td>
                <Td>
                  <div class="flex flex-wrap gap-1">
                    <For each={labelList(t.labels)}>{(l) => <Badge>{l}</Badge>}</For>
                  </div>
                </Td>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
    </Show>
  );
}

// ── the placement policy ────────────────────────────────────────────────────

function PolicySection(props: { manage: boolean }) {
  const [view, { refetch }] = useLiveQuery(
    () => api.get<PolicyView>("/v1/compute/placement-policies"),
    topics,
  );
  const [form, setForm] = createSignal<PolicyForm>(formOf(null));
  const [busy, setBusy] = createSignal(false);
  // The form follows the policy in force when that changes (another person set a version).
  const current = () => (view.error ? null : (view()?.policy ?? null));
  // A live refetch answers a new object each time: the form follows the policy only when its
  // version changes, so an unsaved edit survives every other compute event.
  const version = createMemo(() => current()?.version ?? 0);
  createEffect(on(version, () => setForm(formOf(current()))));
  const body = () => policyBody(form());
  const problem = () => {
    const b = body();
    return "error" in b ? b.error : null;
  };
  const toggleKind = (kind: string, on: boolean) =>
    setForm((f) => ({
      ...f,
      kinds: on ? [...new Set([...f.kinds, kind])] : f.kinds.filter((k) => k !== kind),
    }));

  const save = async () => {
    const b = body();
    if ("error" in b) return;
    setBusy(true);
    try {
      const saved = await api.post<PolicyView>("/v1/compute/placement-policies", b.body);
      toast(`Placement policy version ${saved.policy?.version ?? ""} applies now`, {
        tone: "success",
        description: "Resources that are already placed stay where they are.",
      });
      refetch();
    } catch (error) {
      toast("Policy not saved", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Section
      title="Placement policy"
      description="Where this team's resources may be placed. A new version applies to the next placement; resources that are already placed are not moved."
    >
      <Loaded resource={view} subject="the placement policy" onRetry={refetch}>
        {(v) => (
          <div class="space-y-4">
            <Show
              when={policyLines(v().policy).length > 0}
              fallback={
                <p class="text-sm text-muted-foreground">
                  No rule is set: a resource can be placed on any target this team can use.
                </p>
              }
            >
              <div class="text-sm">
                <p class="font-medium">Version {v().policy?.version} is in force</p>
                <ul class="mt-1 list-disc space-y-0.5 pl-5">
                  <For each={policyLines(v().policy)}>{(line) => <li>{line}</li>}</For>
                </ul>
              </div>
            </Show>
            <Show when={props.manage}>
              <div class="grid max-w-3xl gap-4 sm:grid-cols-2">
                <fieldset>
                  <legend class="text-sm font-medium">Allowed kinds</legend>
                  <p class="text-xs text-muted-foreground">None checked: every kind.</p>
                  <div class="mt-2 space-y-1">
                    <For each={["node", "node-pool", "kubernetes", "gitops", "vm-host"]}>
                      {(kind) => (
                        <label class="flex items-center gap-2 text-sm">
                          <input
                            type="checkbox"
                            checked={form().kinds.includes(kind)}
                            onChange={(e) => toggleKind(kind, e.currentTarget.checked)}
                          />
                          {kindLabel(kind)}
                        </label>
                      )}
                    </For>
                  </div>
                </fieldset>
                <div class="space-y-3">
                  <Field
                    label="Allowed regions"
                    for="policy-regions"
                    hint="Separated by commas. Empty: every region. A target that states no region is refused."
                  >
                    <Input
                      id="policy-regions"
                      placeholder="eu-central, eu-west"
                      value={form().regions}
                      onInput={(e) => setForm((f) => ({ ...f, regions: e.currentTarget.value }))}
                    />
                  </Field>
                  <Field
                    label="Shared targets need at least"
                    for="policy-isolation"
                    hint="For targets offered to this team. Its own targets always pass."
                  >
                    <NativeSelect
                      id="policy-isolation"
                      value={form().minIsolation}
                      onChange={(e) =>
                        setForm((f) => ({ ...f, minIsolation: e.currentTarget.value }))
                      }
                    >
                      <option value="">Any isolation</option>
                      <For each={ISOLATION_LEVELS}>
                        {(level) => <option value={level}>{isolationLabel(level)}</option>}
                      </For>
                    </NativeSelect>
                  </Field>
                  <Field
                    label="Hourly cost limit (USD)"
                    for="policy-cost"
                    hint="Empty: no limit. A target that states no cost passes."
                    error={problem()}
                  >
                    <Input
                      id="policy-cost"
                      inputmode="decimal"
                      placeholder="1.50"
                      value={form().maxHourly}
                      onInput={(e) => setForm((f) => ({ ...f, maxHourly: e.currentTarget.value }))}
                    />
                  </Field>
                </div>
              </div>
              <Button
                variant="secondary"
                loading={busy()}
                disabled={problem() !== null}
                onClick={() => void save()}
              >
                Save as a new version
              </Button>
            </Show>
            <Show when={v().versions.length > 1}>
              <details class="text-sm">
                <summary class="cursor-pointer text-muted-foreground">
                  Earlier versions ({v().versions.length - 1})
                </summary>
                <ul class="mt-2 space-y-1">
                  <For each={v().versions.slice(1)}>
                    {(old) => (
                      <li>
                        <span class="font-medium">Version {old.version}</span>
                        <Show when={old.created_at}>
                          {(at) => (
                            <span class="text-muted-foreground"> · {formatDateTime(at())}</span>
                          )}
                        </Show>
                        <span class="text-muted-foreground">
                          {" · "}
                          {policyLines(old).join("; ") || "no rule"}
                        </span>
                      </li>
                    )}
                  </For>
                </ul>
              </details>
            </Show>
          </div>
        )}
      </Loaded>
    </Section>
  );
}

// ── /infrastructure/targets ───────────────────────────────────────────────

export default function Targets() {
  const manage = () => can("compute:manage");
  const [tab, setTab] = createSignal("workspace");
  const [targets, { refetch }] = useLiveQuery(
    () => api.get<Target[]>("/v1/compute/targets?scope=all"),
    topics,
  );
  const [open, setOpen] = createSignal<Target | null>(null);
  const [confirm, setConfirm] = createSignal<Confirmation | null>(null);
  const own = (list: Target[]) => list.filter((t) => t.scope === "workspace");
  const offered = (list: Target[]) => list.filter((t) => t.scope !== "workspace");

  const remove = (target: Target) =>
    setConfirm({
      title: `Remove ${target.name}?`,
      description:
        "Resources can no longer be placed on it. A target that still has resources placed on it is not removed: move them first.",
      action: "Remove",
      destructive: true,
      failure: "Target not removed",
      run: async () => {
        await api.delete(`/v1/compute/targets/${q(target.id)}`);
        toast(`${target.name} removed`, { tone: "success" });
        setOpen(null);
        refetch();
      },
    });

  return (
    <>
      <PageHeader
        docs="platform/compute"
        local="ever-one targets list"
        title="Targets"
        description="The places this team's resources can run: its own servers and clusters, and those offered to it. A resource's placement names one of them."
        icon={<Server class="h-4 w-4" />}
      />
      <Section title="Targets">
        <Loaded resource={targets} subject="targets" onRetry={refetch}>
          {(list) => (
            <Tabs
              value={tab()}
              onChange={setTab}
              tabs={[
                { value: "workspace", label: `This team's (${own(list()).length})` },
                { value: "offered", label: `Offered (${offered(list()).length})` },
              ]}
            >
              <TabPanel value="workspace" class="mt-4">
                <TargetsTable
                  targets={own(list())}
                  onOpen={setOpen}
                  empty={{
                    title: "No targets of its own yet",
                    description:
                      "Every server the team adds on the Compute page is a target. Clusters are registered with the CLI: ever-one targets create.",
                  }}
                />
              </TabPanel>
              <TabPanel value="offered" class="mt-4">
                <TargetsTable
                  targets={offered(list())}
                  onOpen={setOpen}
                  empty={{
                    title: "Nothing is offered to this team",
                    description:
                      "Shared capacity the platform offers to the team or to its plan appears here.",
                  }}
                />
              </TabPanel>
            </Tabs>
          )}
        </Loaded>
        <Show when={!manage()}>
          <Alert tone="info" class="mt-4" title="Read only">
            Removing targets and changing the placement policy needs the compute:manage permission.
          </Alert>
        </Show>
      </Section>
      <PolicySection manage={manage()} />
      <Show when={open()}>
        {(t) => (
          <TargetDialog
            target={t()}
            manage={manage()}
            onClose={() => setOpen(null)}
            onRemove={remove}
          />
        )}
      </Show>
      <Show when={confirm()}>
        {(c) => <ConfirmDialog confirmation={c()} onClose={() => setConfirm(null)} />}
      </Show>
    </>
  );
}
