/**
 * Approvals (spec 044 decisions 18 to 21): the requests waiting on people, and each environment's
 * rule. Deciding is a person's: the API refuses its requester, anyone the rule does not name, and
 * (where the rule asks for one) a sign-in older than its `recent_auth_minutes`.
 */
import {
  ApiProblem,
  api,
  can,
  me,
  problemMessage,
  useLiveQuery,
  useParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
  Dialog,
  EmptyState,
  Field,
  Input,
  NativeSelect,
  PageHeader,
  StatusChip,
  type StatusTone,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import ShieldCheck from "lucide-solid/icons/shield-check";
import { createEffect, createResource, createSignal, For, type JSX, Show } from "solid-js";

import { AppRights } from "../app-rights";

interface Request {
  id: string;
  environment_id: string;
  action: string;
  subject: string;
  requested_by: string | null;
  reason: string | null;
  required: number;
  recent_auth_minutes: number | null;
  state: string;
  expires_at: string;
  created_at: string;
}

type Who = { account: string } | { group: string };

interface Freeze {
  from: string;
  to: string;
  reason: string;
}

interface Rule {
  required_approvals: number;
  approvers: Who[];
  deployers: Who[];
  allowed_refs: string[];
  require_checks: string[];
  wait_minutes: number;
  recent_auth_minutes: number;
  freeze: Freeze[];
  timeout_hours?: number | null;
  applies_to: string[];
  rollback_without_approval: boolean;
}

interface Stored {
  environment_id: string;
  project_id: string;
  rule: Rule;
  updated_at: string;
}

const STATE_TONE: Record<string, StatusTone> = {
  pending: "warning",
  approved: "success",
  used: "neutral",
  rejected: "danger",
  expired: "neutral",
  void: "neutral",
  canceled: "neutral",
};

const ACTIONS = [
  "deploy",
  "promote",
  "rollback",
  "delete",
  "rollout-wave",
  "bulk-delete",
  "restore",
];

const ago = (at: string) => new Date(at).toLocaleString();

function Panel(props: { title: string; description?: string; children: JSX.Element }) {
  return (
    <Card class="mb-6">
      <CardHeader>
        <CardTitle>{props.title}</CardTitle>
        <Show when={props.description}>
          <CardDescription>{props.description}</CardDescription>
        </Show>
      </CardHeader>
      <CardContent>{props.children}</CardContent>
    </Card>
  );
}

// ── /approvals ──────────────────────────────────────────────────────────────

export default function ApprovalsInbox() {
  const [state, setState] = createSignal("pending");
  const topics = () => (me()?.workspace.id ? [`approvals:${me()?.workspace.id}`] : []);
  const [requests, { refetch }] = useLiveQuery(
    () =>
      api.get<Request[]>(
        `/v1/approvals/requests${state() ? `?state=${encodeURIComponent(state())}` : ""}`,
      ),
    topics,
  );
  createEffect(() => {
    state();
    void refetch();
  });
  const [deciding, setDeciding] = createSignal<{ request: Request; op: string } | null>(null);
  return (
    <>
      <PageHeader
        title="Approvals"
        description="Deployments and deletes waiting on people, on environments you can read."
        icon={<ShieldCheck class="h-4 w-4" />}
        actions={
          <NativeSelect
            aria-label="Show"
            value={state()}
            onChange={(e) => setState(e.currentTarget.value)}
          >
            <option value="pending">Waiting</option>
            <option value="">All</option>
            <option value="approved">Approved</option>
            <option value="rejected">Rejected</option>
            <option value="expired">Expired</option>
          </NativeSelect>
        }
      />
      <Show
        when={
          (state() === "pending" || state() === "") && can("approvals:read") && me()?.workspace.id
        }
        keyed
      >
        {(workspace) => <AppRights workspace={workspace} />}
      </Show>
      <Show
        when={(requests() ?? []).length > 0}
        fallback={
          <EmptyState
            title={
              state() === "pending" ? "No environment requests waiting" : "No environment requests"
            }
            description="An environment with an approval rule holds its deployments and deletes here until enough people approve."
          />
        }
      >
        <Table>
          <THead>
            <tr>
              <Th>What</Th>
              <Th>Where</Th>
              <Th>Needs</Th>
              <Th>State</Th>
              <Th>Asked</Th>
              <Th align="right">
                <span class="sr-only">Actions</span>
              </Th>
            </tr>
          </THead>
          <tbody>
            <For each={requests()}>
              {(r) => (
                <Tr>
                  <Td>
                    <span class="font-medium">{r.action}</span>{" "}
                    <code class="text-xs text-muted-foreground">{r.subject}</code>
                  </Td>
                  <Td>
                    <a
                      class="text-primary hover:underline"
                      href={`/approvals/rules/${r.environment_id}`}
                    >
                      environment rule
                    </a>
                  </Td>
                  <Td>
                    {r.required} approval{r.required === 1 ? "" : "s"}
                    <Show when={r.recent_auth_minutes}>
                      <span class="block text-xs text-muted-foreground">
                        signed in within {r.recent_auth_minutes} min
                      </span>
                    </Show>
                  </Td>
                  <Td>
                    <StatusChip tone={STATE_TONE[r.state] ?? "neutral"} label={r.state} />
                  </Td>
                  <Td class="text-muted-foreground">{ago(r.created_at)}</Td>
                  <Td align="right">
                    <Show when={r.state === "pending"}>
                      <Button size="sm" onClick={() => setDeciding({ request: r, op: "approve" })}>
                        Approve
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        onClick={() => setDeciding({ request: r, op: "reject" })}
                      >
                        Reject
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        onClick={() => setDeciding({ request: r, op: "cancel" })}
                      >
                        Cancel
                      </Button>
                      <Show when={can("approvals:manage")}>
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() => setDeciding({ request: r, op: "override" })}
                        >
                          Override
                        </Button>
                      </Show>
                    </Show>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
      <Show when={deciding()}>
        {(d) => (
          <Decide
            request={d().request}
            op={d().op}
            onClose={() => setDeciding(null)}
            onDone={() => {
              setDeciding(null);
              void refetch();
            }}
          />
        )}
      </Show>
    </>
  );
}

const OP_COPY: Record<string, { title: string; button: string; field?: string }> = {
  approve: { title: "Approve", button: "Approve", field: "Comment (optional)" },
  reject: { title: "Reject", button: "Reject", field: "Comment (optional)" },
  cancel: { title: "Cancel the request", button: "Cancel the request" },
  override: {
    title: "Override its approvals",
    button: "Override",
    field: "Why (20 characters or more)",
  },
};

function Decide(props: { request: Request; op: string; onClose: () => void; onDone: () => void }) {
  const copy = () => OP_COPY[props.op] ?? { title: props.op, button: props.op };
  const [text, setText] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const send = async () => {
    setBusy(true);
    const body =
      props.op === "override"
        ? { reason: text().trim() }
        : props.op === "cancel"
          ? undefined
          : text().trim()
            ? { comment: text().trim() }
            : undefined;
    try {
      await api.post(`/v1/approvals/requests/${props.request.id}:${props.op}`, body);
      toast(`${copy().title}: done`);
      props.onDone();
    } catch (error) {
      toast(`Could not ${props.op}`, { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`${copy().title}: ${props.request.action} ${props.request.subject}`}
      description={
        props.op === "override"
          ? "It goes ahead without the approvals it waits for. The reason is kept in the audit log and every approver is told."
          : undefined
      }
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Back
          </Button>
          <Button
            variant={props.op === "approve" ? "default" : "destructive"}
            disabled={busy() || (props.op === "override" && text().trim().length < 20)}
            onClick={send}
          >
            {copy().button}
          </Button>
        </>
      }
    >
      <Show when={copy().field} fallback={<span />}>
        {(label) => (
          <Field label={label()} for="decide-text">
            <Input
              id="decide-text"
              value={text()}
              onInput={(e) => setText(e.currentTarget.value)}
            />
          </Field>
        )}
      </Show>
      <Show when={props.request.recent_auth_minutes && props.op === "approve"}>
        <Alert class="mt-3" tone="info">
          This rule counts an approval only from a sign-in, or a second-factor proof, within the
          last {props.request.recent_auth_minutes} minutes.
        </Alert>
      </Show>
    </Dialog>
  );
}

// ── /approvals/rules/:environment ───────────────────────────────────────────

const EMPTY: Rule = {
  required_approvals: 1,
  approvers: [],
  deployers: [],
  allowed_refs: [],
  require_checks: [],
  wait_minutes: 0,
  recent_auth_minutes: 0,
  freeze: [],
  timeout_hours: null,
  applies_to: ["deploy", "promote", "rollback"],
  rollback_without_approval: true,
};

const list = (text: string) =>
  text
    .split(",")
    .map((s) => s.trim())
    .filter(Boolean);

export function EnvironmentRule() {
  const params = useParams<{ environment: string }>();
  const path = () => `/v1/approvals/rules/${encodeURIComponent(params.environment)}`;
  const [stored, { refetch }] = createResource(async () => {
    try {
      return await api.get<Stored>(path());
    } catch (error) {
      if (error instanceof ApiProblem && error.status === 404) return null;
      throw error;
    }
  });
  const [rule, setRule] = createSignal<Rule>(EMPTY);
  createEffect(() => {
    const s = stored();
    if (s) setRule({ ...EMPTY, ...s.rule });
  });
  const [members] = createResource(() =>
    api.get<{ account_id: string; name: string; email: string }[]>("/v1/teams/current/members"),
  );
  const [groups] = createResource(() =>
    api.get<{ id: string; name: string }[]>("/v1/teams/current/groups").catch(() => []),
  );
  const manage = () => can("approvals:manage");
  const set = <K extends keyof Rule>(key: K, value: Rule[K]) =>
    setRule({ ...rule(), [key]: value });
  const holds = (who: Who) =>
    rule().approvers.some((a) => JSON.stringify(a) === JSON.stringify(who));
  const toggleApprover = (who: Who) =>
    set(
      "approvers",
      holds(who)
        ? rule().approvers.filter((a) => JSON.stringify(a) !== JSON.stringify(who))
        : [...rule().approvers, who],
    );
  const [freeze, setFreeze] = createSignal<Freeze>({ from: "", to: "", reason: "" });
  const [lifting, setLifting] = createSignal(false);
  const [why, setWhy] = createSignal("");
  const [minutes, setMinutes] = createSignal("60");
  const save = async () => {
    try {
      await api.put(path(), rule());
      toast("Rule saved");
      void refetch();
    } catch (error) {
      toast("Could not save the rule", { description: problemMessage(error), tone: "danger" });
    }
  };
  const remove = async () => {
    try {
      await api.delete(path());
      toast("Rule removed: nothing here waits for approval now");
      setRule(EMPTY);
      void refetch();
    } catch (error) {
      toast("Could not remove the rule", { description: problemMessage(error), tone: "danger" });
    }
  };
  const lift = async () => {
    try {
      await api.post(`${path()}:override`, { reason: why().trim(), minutes: Number(minutes()) });
      toast(`Freezes lifted for ${minutes()} minutes`);
      setLifting(false);
      setWhy("");
    } catch (error) {
      toast("Could not lift the freezes", { description: problemMessage(error), tone: "danger" });
    }
  };
  return (
    <>
      <PageHeader
        title="Approval rule"
        description="While an environment has a rule, its deployments (and, if you choose, deletes) wait for people to approve them."
        icon={<ShieldCheck class="h-4 w-4" />}
        actions={
          <Show when={stored()}>
            <Badge tone="primary">In force</Badge>
          </Show>
        }
      />
      <Show when={stored() === null}>
        <Alert class="mb-6" tone="info">
          This environment has no rule: nothing here waits for approval. Start from a preset, or set
          the fields below.
          <span class="mt-2 flex flex-wrap gap-2">
            <Button size="sm" variant="secondary" onClick={() => setRule({ ...EMPTY })}>
              1 approval
            </Button>
            <Button
              size="sm"
              variant="secondary"
              onClick={() => setRule({ ...EMPTY, required_approvals: 2, allowed_refs: ["main"] })}
            >
              2 approvals, main only
            </Button>
          </span>
        </Alert>
      </Show>
      <Panel title="Who approves">
        <div class="space-y-4">
          <Field
            label="Approvals needed"
            for="rule-count"
            hint="Distinct people, never the one who asked: 0 to 5."
          >
            <Input
              id="rule-count"
              type="number"
              min="0"
              max="5"
              value={String(rule().required_approvals)}
              onInput={(e) => set("required_approvals", Number(e.currentTarget.value))}
            />
          </Field>
          <div>
            <p class="mb-2 text-sm font-medium">Approvers</p>
            <p class="mb-2 text-xs text-muted-foreground">
              None chosen: anyone who may approve deployments there.
            </p>
            <div class="grid max-h-56 gap-1 overflow-y-auto sm:grid-cols-2">
              <For each={members()}>
                {(m) => (
                  <label class="flex items-center gap-2 text-sm">
                    <input
                      type="checkbox"
                      checked={holds({ account: m.account_id })}
                      onChange={() => toggleApprover({ account: m.account_id })}
                    />
                    {m.name || m.email}
                  </label>
                )}
              </For>
              <For each={groups()}>
                {(g) => (
                  <label class="flex items-center gap-2 text-sm">
                    <input
                      type="checkbox"
                      checked={holds({ group: g.id })}
                      onChange={() => toggleApprover({ group: g.id })}
                    />
                    group {g.name}
                  </label>
                )}
              </For>
            </div>
          </div>
          <Field
            label="Recent sign-in (minutes)"
            for="rule-recent"
            hint="An approval counts only from someone who signed in, or proved a second factor, this recently. 0 is off."
          >
            <Input
              id="rule-recent"
              type="number"
              min="0"
              max="1440"
              value={String(rule().recent_auth_minutes)}
              onInput={(e) => set("recent_auth_minutes", Number(e.currentTarget.value))}
            />
          </Field>
        </div>
      </Panel>
      <Panel title="What it holds">
        <div class="space-y-4">
          <div class="flex flex-wrap gap-3">
            <For each={ACTIONS}>
              {(a) => (
                <label class="flex items-center gap-2 text-sm">
                  <input
                    type="checkbox"
                    checked={rule().applies_to.includes(a)}
                    onChange={() =>
                      set(
                        "applies_to",
                        rule().applies_to.includes(a)
                          ? rule().applies_to.filter((x) => x !== a)
                          : [...rule().applies_to, a],
                      )
                    }
                  />
                  {a}
                </label>
              )}
            </For>
          </div>
          <label class="flex items-center gap-2 text-sm">
            <input
              type="checkbox"
              checked={rule().rollback_without_approval}
              onChange={(e) => set("rollback_without_approval", e.currentTarget.checked)}
            />
            A rollback to a release that already ran here needs no approval
          </label>
          <div class="grid gap-3 sm:grid-cols-2">
            <Field
              label="Allowed branches"
              for="rule-refs"
              hint="Comma-separated globs, such as main. Empty: any."
            >
              <Input
                id="rule-refs"
                value={rule().allowed_refs.join(", ")}
                onInput={(e) => set("allowed_refs", list(e.currentTarget.value))}
              />
            </Field>
            <Field
              label="Required checks"
              for="rule-checks"
              hint="Commit checks that must be green, comma-separated."
            >
              <Input
                id="rule-checks"
                value={rule().require_checks.join(", ")}
                onInput={(e) => set("require_checks", list(e.currentTarget.value))}
              />
            </Field>
            <Field label="Wait after the last approval (minutes)" for="rule-wait">
              <Input
                id="rule-wait"
                type="number"
                min="0"
                max="1440"
                value={String(rule().wait_minutes)}
                onInput={(e) => set("wait_minutes", Number(e.currentTarget.value))}
              />
            </Field>
            <Field label="Waits at most (hours)" for="rule-timeout" hint="72 when empty.">
              <Input
                id="rule-timeout"
                type="number"
                min="1"
                max="720"
                value={rule().timeout_hours ? String(rule().timeout_hours) : ""}
                onInput={(e) =>
                  set("timeout_hours", e.currentTarget.value ? Number(e.currentTarget.value) : null)
                }
              />
            </Field>
          </div>
        </div>
      </Panel>
      <Panel
        title="Freezes"
        description="Nothing deploys here during a freeze, manual deploys included."
      >
        <Show when={rule().freeze.length > 0} fallback={<p class="mb-4 text-sm">No freezes.</p>}>
          <ul class="mb-4 divide-y divide-border text-sm">
            <For each={rule().freeze}>
              {(f, i) => (
                <li class="flex items-center justify-between gap-2 py-2">
                  <span>
                    {ago(f.from)} to {ago(f.to)}
                    <span class="block text-xs text-muted-foreground">{f.reason}</span>
                  </span>
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={!manage()}
                    onClick={() =>
                      set(
                        "freeze",
                        rule().freeze.filter((_, n) => n !== i()),
                      )
                    }
                  >
                    Remove
                  </Button>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <div class="grid gap-2 sm:grid-cols-[auto_auto_1fr_auto]">
          <Input
            aria-label="Freeze from"
            type="datetime-local"
            value={freeze().from}
            onInput={(e) => setFreeze({ ...freeze(), from: e.currentTarget.value })}
          />
          <Input
            aria-label="Freeze until"
            type="datetime-local"
            value={freeze().to}
            onInput={(e) => setFreeze({ ...freeze(), to: e.currentTarget.value })}
          />
          <Input
            aria-label="Why"
            placeholder="Year-end freeze"
            value={freeze().reason}
            onInput={(e) => setFreeze({ ...freeze(), reason: e.currentTarget.value })}
          />
          <Button
            variant="secondary"
            disabled={!manage() || !freeze().from || !freeze().to || !freeze().reason.trim()}
            onClick={() => {
              const f = freeze();
              set("freeze", [
                ...rule().freeze,
                {
                  from: new Date(f.from).toISOString(),
                  to: new Date(f.to).toISOString(),
                  reason: f.reason.trim(),
                },
              ]);
              setFreeze({ from: "", to: "", reason: "" });
            }}
          >
            Add
          </Button>
        </div>
        <Show when={stored() && manage()}>
          <div class="mt-4">
            <Button size="sm" variant="ghost" onClick={() => setLifting(true)}>
              Lift the freezes for a while…
            </Button>
          </div>
        </Show>
      </Panel>
      <div class="flex flex-wrap justify-end gap-2">
        <Show when={stored() && manage()}>
          <Button variant="ghost" onClick={remove}>
            Remove the rule
          </Button>
        </Show>
        <Button disabled={!manage()} onClick={save}>
          Save the rule
        </Button>
      </div>
      <Dialog
        open={lifting()}
        onOpenChange={setLifting}
        title="Lift the freezes"
        description="Only while a freeze is in force or starts within that time. The rule's approvals are still asked for, and the reason is kept in the audit log."
        footer={
          <>
            <Button variant="secondary" onClick={() => setLifting(false)}>
              Back
            </Button>
            <Button variant="destructive" disabled={why().trim().length < 20} onClick={lift}>
              Lift them
            </Button>
          </>
        }
      >
        <div class="space-y-4">
          <Field label="Why (20 characters or more)" for="lift-why">
            <Input id="lift-why" value={why()} onInput={(e) => setWhy(e.currentTarget.value)} />
          </Field>
          <Field label="For" for="lift-minutes">
            <NativeSelect
              id="lift-minutes"
              value={minutes()}
              onChange={(e) => setMinutes(e.currentTarget.value)}
            >
              <option value="30">30 minutes</option>
              <option value="60">an hour</option>
              <option value="240">4 hours</option>
              <option value="1440">a day</option>
            </NativeSelect>
          </Field>
        </div>
      </Dialog>
    </>
  );
}
