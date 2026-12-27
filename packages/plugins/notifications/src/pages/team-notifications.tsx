import { api, can, me, problemMessage, useLiveQuery, useSearchParams } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Loaded,
  NativeSelect,
  PageHeader,
  StatusChip,
  Switch,
  Table,
  TabPanel,
  Tabs,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import BellRing from "lucide-solid/icons/bell-ring";
import Plus from "lucide-solid/icons/plus";
import { createResource, createSignal, For, Show } from "solid-js";
import { ChannelDialog } from "../team/channel-dialog";
import {
  type CatalogueEntry,
  type Channel,
  channelPath,
  type Delivery,
  deliveryTone,
  type Kind,
  kindName,
  matchSummary,
  type Recipients,
  type Rule,
  recipientsSummary,
  replayable,
  rulePath,
  scopeSummary,
  type TestAnswer,
} from "../team/model";
import { RuleDialog } from "../team/rule-dialog";

// ── /settings/notifications ─────────────────────────────────────────────────

const topics = () => (me() ? [`notifications-admin:${me()?.workspace.id}`] : []);

const STATE_TONE = { active: "success", failing: "warning", disabled: "neutral" } as const;

interface Pending {
  title: string;
  description: string;
  action: string;
  run: () => Promise<unknown>;
}

function ChannelsTab(props: {
  channels: Channel[];
  kinds: Kind[];
  refetch: () => void;
  confirm: (p: Pending) => void;
}) {
  const [editing, setEditing] = createSignal<Channel | null>(null);
  const [adding, setAdding] = createSignal(false);
  const [testing, setTesting] = createSignal<string | null>(null);

  const test = async (c: Channel) => {
    setTesting(c.id);
    try {
      const answer = await api.post<TestAnswer>(`${channelPath(c.id)}/test`, {});
      if (answer.ok) {
        toast(`Sent a test to ${c.name}`, {
          description: `${answer.status ? `Status ${answer.status}, ` : ""}${answer.latency_ms} ms`,
          tone: "success",
        });
      } else {
        toast(`${c.name} did not take the test`, {
          description: answer.error,
          tone: "danger",
        });
      }
    } catch (error) {
      toast("Could not test", { description: problemMessage(error), tone: "danger" });
    } finally {
      setTesting(null);
    }
  };

  const setEnabled = async (c: Channel, enabled: boolean) => {
    try {
      await api.post(`${channelPath(c.id)}/enable`, { enabled });
      toast(enabled ? `${c.name} is on` : `${c.name} is off`, { tone: "success" });
      props.refetch();
    } catch (error) {
      toast("Could not change it", { description: problemMessage(error), tone: "danger" });
    }
  };

  return (
    <div class="space-y-4">
      <div class="flex justify-end">
        <Button onClick={() => setAdding(true)}>
          <Plus class="h-4 w-4" />
          Add channel
        </Button>
      </div>
      <Show
        when={props.channels.length > 0}
        fallback={
          <EmptyState
            title="No channels yet"
            description="Add Slack, email, a webhook or another channel, then a rule that sends to it."
          />
        }
      >
        <Table>
          <THead>
            <Th>Name</Th>
            <Th>Kind</Th>
            <Th>Who or where</Th>
            <Th>State</Th>
            <Th>
              <span class="sr-only">Actions</span>
            </Th>
          </THead>
          <tbody>
            <For each={props.channels}>
              {(c) => (
                <Tr>
                  <Td class="font-medium">{c.name}</Td>
                  <Td>{kindName(c.kind)}</Td>
                  <Td class="text-sm text-muted-foreground">
                    <Show
                      when={c.kind === "email" || c.kind === "in_app"}
                      fallback={<span>{String(c.config.url ?? c.config.channel ?? "")}</span>}
                    >
                      {recipientsSummary(c.config.recipients as Recipients | undefined)}
                      <Show when={c.addresses.length > 0}>
                        <span class="block text-xs">
                          {c.addresses.filter((a) => a.confirmed).length} of {c.addresses.length}{" "}
                          fixed addresses confirmed
                        </span>
                      </Show>
                    </Show>
                  </Td>
                  <Td>
                    <StatusChip tone={STATE_TONE[c.state]} label={c.state} />
                    <Show when={c.disabled_reason}>
                      <span class="block text-xs text-muted-foreground">{c.disabled_reason}</span>
                    </Show>
                  </Td>
                  <Td class="whitespace-nowrap text-right">
                    <div class="inline-flex gap-1">
                      <Button
                        variant="ghost"
                        size="sm"
                        loading={testing() === c.id}
                        onClick={() => void test(c)}
                      >
                        Test
                      </Button>
                      <Button variant="ghost" size="sm" onClick={() => setEditing(c)}>
                        Edit
                      </Button>
                      <Button
                        variant="ghost"
                        size="sm"
                        onClick={() => void setEnabled(c, c.state === "disabled")}
                      >
                        {c.state === "disabled" ? "Turn on" : "Turn off"}
                      </Button>
                      <Button
                        variant="ghost"
                        size="sm"
                        onClick={() =>
                          props.confirm({
                            title: `Delete ${c.name}?`,
                            description:
                              "Its rules stop sending to it, and its delivery log goes with it.",
                            action: "Delete",
                            run: () => api.delete(channelPath(c.id)),
                          })
                        }
                      >
                        Delete
                      </Button>
                    </div>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
      <Show when={adding() || editing()}>
        <ChannelDialog
          kinds={props.kinds}
          channel={editing()}
          onDone={() => {
            setAdding(false);
            setEditing(null);
            props.refetch();
          }}
          onClose={() => {
            setAdding(false);
            setEditing(null);
          }}
        />
      </Show>
    </div>
  );
}

function RulesTab(props: {
  rules: Rule[];
  channels: Channel[];
  catalogue: CatalogueEntry[];
  refetch: () => void;
  confirm: (p: Pending) => void;
}) {
  const [editing, setEditing] = createSignal<Rule | null>(null);
  const [adding, setAdding] = createSignal(false);
  const names = (ids: string[]) =>
    ids.map((id) => props.channels.find((c) => c.id === id)?.name ?? id).join(", ");

  const setEnabled = async (r: Rule, enabled: boolean) => {
    try {
      await api.patch(rulePath(r.id), { enabled });
      props.refetch();
    } catch (error) {
      toast("Could not change it", { description: problemMessage(error), tone: "danger" });
    }
  };

  return (
    <div class="space-y-4">
      <div class="flex justify-end">
        <Button onClick={() => setAdding(true)}>
          <Plus class="h-4 w-4" />
          Add rule
        </Button>
      </div>
      <Show
        when={props.rules.length > 0}
        fallback={<EmptyState title="No rules" description="A rule sends notices to channels." />}
      >
        <Table>
          <THead>
            <Th>Rule</Th>
            <Th>Notices</Th>
            <Th>Where</Th>
            <Th>To</Th>
            <Th>On</Th>
            <Th>
              <span class="sr-only">Actions</span>
            </Th>
          </THead>
          <tbody>
            <For each={props.rules}>
              {(r) => (
                <Tr>
                  <Td class="font-medium">
                    {r.name}
                    <Show when={r.builtin}>
                      <span class="ml-2">
                        <Badge>default</Badge>
                      </span>
                    </Show>
                  </Td>
                  <Td class="text-sm">{matchSummary(r.match)}</Td>
                  <Td class="text-sm text-muted-foreground">{scopeSummary(r.scope)}</Td>
                  <Td class="text-sm">
                    {names(r.channel_ids)}
                    <Show when={r.delivery !== "immediate"}>
                      <span class="block text-xs text-muted-foreground">
                        {r.delivery === "digest" ? "in the digest" : "at once and in the digest"}
                      </span>
                    </Show>
                  </Td>
                  <Td>
                    <Switch
                      checked={r.enabled}
                      label={`${r.name} on`}
                      onChange={(on) => void setEnabled(r, on)}
                    />
                  </Td>
                  <Td class="whitespace-nowrap text-right">
                    <div class="inline-flex gap-1">
                      <Button variant="ghost" size="sm" onClick={() => setEditing(r)}>
                        Edit
                      </Button>
                      <Button
                        variant="ghost"
                        size="sm"
                        onClick={() =>
                          props.confirm({
                            title: `Delete ${r.name}?`,
                            description: r.builtin
                              ? "A default rule deleted is not made again."
                              : "Its channels stop hearing what it sent them.",
                            action: "Delete",
                            run: () => api.delete(rulePath(r.id)),
                          })
                        }
                      >
                        Delete
                      </Button>
                    </div>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
      <Show when={adding() || editing()}>
        <RuleDialog
          rule={editing()}
          channels={props.channels}
          catalogue={props.catalogue}
          onDone={() => {
            setAdding(false);
            setEditing(null);
            props.refetch();
          }}
          onClose={() => {
            setAdding(false);
            setEditing(null);
          }}
        />
      </Show>
    </div>
  );
}

const STATUSES = ["sent", "failed", "pending", "suppressed", "grouped", "held"] as const;

function LogTab(props: { channels: Channel[] }) {
  const [channel, setChannel] = createSignal("");
  const [status, setStatus] = createSignal("");
  const query = () => {
    const q = new URLSearchParams();
    if (channel()) q.set("channel", channel());
    if (status()) q.set("status", status());
    const text = q.toString();
    return `/v1/notifications/deliveries${text ? `?${text}` : ""}`;
  };
  const [log, { refetch }] = useLiveQuery(() => api.get<Delivery[]>(query()), topics);

  const replay = async (d: Delivery) => {
    try {
      await api.post(`/v1/notifications/deliveries/${encodeURIComponent(d.id)}/replay`, {});
      toast("Sending it again", { tone: "success" });
      refetch();
    } catch (error) {
      toast("Could not replay", { description: problemMessage(error), tone: "danger" });
    }
  };

  return (
    <div class="space-y-4">
      <div class="flex flex-wrap gap-3">
        <Field label="Channel" for="log-channel">
          <NativeSelect
            id="log-channel"
            value={channel()}
            onChange={(e) => {
              setChannel(e.currentTarget.value);
              refetch();
            }}
          >
            <option value="">Every channel</option>
            <For each={props.channels}>{(c) => <option value={c.id}>{c.name}</option>}</For>
          </NativeSelect>
        </Field>
        <Field label="Status" for="log-status">
          <NativeSelect
            id="log-status"
            value={status()}
            onChange={(e) => {
              setStatus(e.currentTarget.value);
              refetch();
            }}
          >
            <option value="">Any</option>
            <For each={STATUSES}>{(s) => <option value={s}>{s}</option>}</For>
          </NativeSelect>
        </Field>
      </div>
      <Loaded resource={log} subject="the delivery log">
        {(rows) => (
          <Show
            when={rows().length > 0}
            fallback={<EmptyState title="Nothing sent yet" description="Deliveries show here." />}
          >
            <Table>
              <THead>
                <Th>When</Th>
                <Th>Notice</Th>
                <Th>Channel</Th>
                <Th>Status</Th>
                <Th>Answer</Th>
                <Th>
                  <span class="sr-only">Actions</span>
                </Th>
              </THead>
              <tbody>
                <For each={rows()}>
                  {(d) => (
                    <Tr>
                      <Td class="whitespace-nowrap text-sm">{formatDateTime(d.created_at)}</Td>
                      <Td class="text-sm">
                        {d.title ?? d.event_type}
                        <code class="block text-xs text-muted-foreground">{d.event_type}</code>
                      </Td>
                      <Td class="text-sm">{d.channel}</Td>
                      <Td>
                        <StatusChip tone={deliveryTone(d.status)} label={d.status} />
                        <Show when={d.attempts > 1}>
                          <span class="block text-xs text-muted-foreground">
                            {d.attempts} attempts
                          </span>
                        </Show>
                      </Td>
                      <Td class="text-sm text-muted-foreground">
                        {d.last_error ??
                          d.suppressed_reason ??
                          (d.last_status ? `Status ${d.last_status}` : "")}
                      </Td>
                      <Td class="text-right">
                        <Show when={replayable(d)}>
                          <Button variant="ghost" size="sm" onClick={() => void replay(d)}>
                            Send again
                          </Button>
                        </Show>
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
    </div>
  );
}

function Confirm(props: { pending: Pending; onClose: () => void; onDone: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const run = async () => {
    setBusy(true);
    try {
      await props.pending.run();
      props.onDone();
    } catch (error) {
      toast("Could not do it", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={props.pending.title}
      description={props.pending.description}
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button variant="destructive" loading={busy()} onClick={() => void run()}>
            {props.pending.action}
          </Button>
        </>
      }
    />
  );
}

export default function TeamNotifications() {
  const [search, setSearch] = useSearchParams();
  const tab = () => (typeof search.tab === "string" ? search.tab : "channels");
  const [channels, { refetch: refetchChannels }] = useLiveQuery(
    () => api.get<Channel[]>("/v1/notifications/channels"),
    topics,
  );
  const [rules, { refetch: refetchRules }] = useLiveQuery(
    () => api.get<Rule[]>("/v1/notifications/rules"),
    topics,
  );
  const [kinds] = createResource(() => api.get<Kind[]>("/v1/notifications/kinds"));
  const [catalogue] = createResource(() =>
    api.get<CatalogueEntry[]>("/v1/notifications/catalogue"),
  );
  const [pending, setPending] = createSignal<Pending | null>(null);
  const list = () => (channels.error ? [] : (channels() ?? []));

  return (
    <div class="space-y-6">
      <PageHeader
        title="Notifications"
        description="Where the team's notices go: its channels, the rules that send to them, and what was sent."
        icon={<BellRing class="h-5 w-5" />}
        local="ever-one notifications channels list"
        docs="platform/notifications"
      />
      <Show
        when={can("notifications:manage")}
        fallback={
          <EmptyState
            title="Admins and owners manage the team's notifications"
            description="Your own notification settings are on your account page."
          />
        }
      >
        <Tabs
          value={tab()}
          onChange={(value) => setSearch({ tab: value })}
          tabs={[
            { value: "channels", label: "Channels" },
            { value: "rules", label: "Rules" },
            { value: "log", label: "Delivery log" },
          ]}
        >
          <TabPanel value="channels">
            <Loaded resource={channels} subject="the channels">
              {(rows) => (
                <ChannelsTab
                  channels={rows()}
                  kinds={kinds.error ? [] : (kinds() ?? [])}
                  refetch={refetchChannels}
                  confirm={setPending}
                />
              )}
            </Loaded>
          </TabPanel>
          <TabPanel value="rules">
            <Loaded resource={rules} subject="the rules">
              {(rows) => (
                <RulesTab
                  rules={rows()}
                  channels={list()}
                  catalogue={catalogue.error ? [] : (catalogue() ?? [])}
                  refetch={refetchRules}
                  confirm={setPending}
                />
              )}
            </Loaded>
          </TabPanel>
          <TabPanel value="log">
            <LogTab channels={list()} />
          </TabPanel>
        </Tabs>
      </Show>
      <Show when={pending()}>
        {(p) => (
          <Confirm
            pending={p()}
            onClose={() => setPending(null)}
            onDone={() => {
              setPending(null);
              refetchChannels();
              refetchRules();
            }}
          />
        )}
      </Show>
    </div>
  );
}
