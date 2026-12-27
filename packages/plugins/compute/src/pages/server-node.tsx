// The node agent on the server page (spec 025 / H04): its health findings, labels, roles and
// release channel, link history, the uninstall (plan first) and the revocation, and connecting a
// server over SSH.
import { A, api, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Copyable,
  Dialog,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PlanPreview,
  Section,
  StatusChip,
  Switch,
  Textarea,
  toast,
} from "@ever-one/ui";
import { createSignal, For, type JSX, Show } from "solid-js";
import type { Server } from "../model";
import {
  type AgentChannel,
  checkView,
  type Finding,
  findingView,
  identityView,
  type LinkEvent,
  labelChange,
  labelsText,
  linkEventView,
  parseLabels,
  type Report,
  type UninstallStep,
  uninstallRows,
  uninstallSummary,
} from "../node";
import { topics } from "../shared";

/** What the page reads of a server beyond the list's `Server`. */
export interface NodeServer extends Server {
  identity?: {
    certified: boolean;
    certificate_until: string | null;
    revoked_at: string | null;
  } | null;
  findings?: Finding[] | null;
  labels?: Record<string, string> | null;
  roles?: string[] | null;
  agent?: AgentChannel | null;
}

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <>
      <dt class="text-muted-foreground">{props.label}</dt>
      <dd>{props.children}</dd>
    </>
  );
}

/** The identity line, for the Connection section. */
export function IdentityRow(props: { server: NodeServer }) {
  const view = () => identityView(props.server.identity);
  return (
    <Row label="Identity">
      <StatusChip tone={view().tone} label={view().label} />
      <Show when={view().detail}>
        <span class="block text-xs text-muted-foreground">{view().detail}</span>
      </Show>
    </Row>
  );
}

/** Host findings that count (decision 17a): what the agent's probes found for 30 s. */
export function HealthSection(props: { server: NodeServer }) {
  const findings = () => props.server.findings ?? [];
  return (
    <Section
      title="Host health"
      description="The agent checks disk, inodes, clock, DNS and the container engine every 10 seconds; a problem shows here after 30 seconds."
    >
      <Show
        when={findings().length > 0}
        fallback={
          <p class="text-sm text-muted-foreground">
            {props.server.link?.mode === "offline" || !props.server.link
              ? "Nothing reported while the agent is offline."
              : "No host problems."}
          </p>
        }
      >
        <ul class="space-y-2 text-sm">
          <For each={findings()}>
            {(f) => {
              const view = findingView(f);
              return (
                <li class="flex items-baseline gap-2">
                  <StatusChip
                    tone={view.tone}
                    label={f.status === "fail" ? "Failing" : "Warning"}
                  />
                  <span class="font-medium">{view.label}</span>
                  <Show when={view.detail}>
                    <span class="text-muted-foreground">{view.detail}</span>
                  </Show>
                  <span class="ml-auto text-xs text-muted-foreground">
                    since {formatDateTime(f.since)}
                  </span>
                </li>
              );
            }}
          </For>
        </ul>
      </Show>
    </Section>
  );
}

/** Labels, roles and the release channel, with an editor for people who manage compute. */
export function LabelsSection(props: { server: NodeServer; manage: boolean; refetch: () => void }) {
  const [editing, setEditing] = createSignal(false);
  const labels = () =>
    Object.entries(props.server.labels ?? {}).sort(([a], [b]) => a.localeCompare(b));
  const roles = () => props.server.roles ?? ["run"];
  const agent = () => props.server.agent ?? { channel: "stable", pin: null };
  return (
    <Section
      title="Labels and roles"
      description="Placement selects servers by their labels (`tier=prod`) and server groups; Ever One adds ever.arch, ever.provider, ever.region and ever.role on the server's target."
      actions={
        <Show when={props.manage}>
          <Button variant="secondary" size="sm" onClick={() => setEditing(true)}>
            Edit
          </Button>
        </Show>
      }
    >
      <dl class="grid grid-cols-[minmax(7rem,auto)_1fr] gap-x-4 gap-y-2 text-sm">
        <Row label="Labels">
          <Show
            when={labels().length > 0}
            fallback={<span class="text-muted-foreground">None</span>}
          >
            <span class="flex flex-wrap gap-1">
              <For each={labels()}>
                {([k, v]) => <Badge tone="neutral">{v ? `${k}=${v}` : k}</Badge>}
              </For>
            </span>
          </Show>
        </Row>
        <Row label="Roles">
          {roles()
            .map((r) => (r === "build" ? "builds" : "workloads"))
            .join(", ")}
        </Row>
        <Row label="Agent updates">
          {agent().pin ? `pinned to ${agent().pin}` : `follows ${agent().channel}`}
        </Row>
      </dl>
      <Show when={editing()}>
        <LabelsDialog
          server={props.server}
          onClose={() => setEditing(false)}
          onSaved={props.refetch}
        />
      </Show>
    </Section>
  );
}

function LabelsDialog(props: { server: NodeServer; onClose: () => void; onSaved: () => void }) {
  const [text, setText] = createSignal(labelsText(props.server.labels));
  const [build, setBuild] = createSignal((props.server.roles ?? []).includes("build"));
  const [channel, setChannel] = createSignal(props.server.agent?.channel ?? "stable");
  const [pin, setPin] = createSignal(props.server.agent?.pin ?? "");
  const [busy, setBusy] = createSignal(false);
  const parsed = () => parseLabels(text());
  const error = () => {
    const p = parsed();
    return "error" in p ? p.error : null;
  };
  const save = async () => {
    const p = parsed();
    if ("error" in p) return;
    setBusy(true);
    const base = `/v1/compute/servers/${encodeURIComponent(props.server.id)}`;
    try {
      const change = labelChange(props.server.labels ?? {}, p.labels);
      if (Object.keys(change).length > 0) await api.put(`${base}/labels`, { labels: change });
      // Only what changed is written (each write is audited).
      if (build() !== (props.server.roles ?? []).includes("build")) {
        await api.put(`${base}/roles`, { roles: build() ? ["run", "build"] : ["run"] });
      }
      const nextPin = pin().trim() || null;
      if (
        channel() !== (props.server.agent?.channel ?? "stable") ||
        nextPin !== (props.server.agent?.pin ?? null)
      ) {
        await api.put(`${base}/agent`, { channel: channel(), pin: nextPin });
      }
      toast("Saved", { tone: "success" });
      props.onSaved();
      props.onClose();
    } catch (e) {
      toast("Could not save", { description: problemMessage(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Labels and roles of ${props.server.name}`}
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button loading={busy()} disabled={error() !== null} onClick={() => void save()}>
            Save
          </Button>
        </>
      }
    >
      <div class="space-y-4">
        <Field
          label="Labels"
          for="labels"
          hint="One key=value per line; remove a line to remove the label."
          error={error()}
        >
          <Textarea
            id="labels"
            value={text()}
            onInput={(e) => setText(e.currentTarget.value)}
            rows={5}
            class="font-mono"
          />
        </Field>
        <Switch
          checked={build()}
          onChange={setBuild}
          label="Runs builds too (adds ever.role=builder)"
        />
        <Field
          label="Agent updates"
          for="channel"
          hint="Pin a version to keep the agent on it; empty follows the channel."
        >
          <div class="flex gap-2">
            <NativeSelect
              id="channel"
              value={channel()}
              onChange={(e) => setChannel(e.currentTarget.value)}
            >
              <option value="stable">stable</option>
              <option value="beta">beta</option>
              <option value="edge">edge</option>
            </NativeSelect>
            <Input
              placeholder="pin, e.g. 0.4.0"
              value={pin()}
              onInput={(e) => setPin(e.currentTarget.value)}
            />
          </div>
        </Field>
      </div>
    </Dialog>
  );
}

/** When the agent's link came up, went down or was refused, and why. */
export function LinkHistorySection(props: { server: NodeServer }) {
  const [history, { refetch }] = useLiveQuery(
    () =>
      api.get<{ events: LinkEvent[] }>(
        `/v1/compute/servers/${encodeURIComponent(props.server.id)}/link-history?limit=20`,
      ),
    topics,
  );
  return (
    <Section
      title="Link history"
      description="The agent's last 20 connections and disconnections, newest first."
    >
      <Loaded resource={history} subject="the link history" onRetry={refetch}>
        {(h) => (
          <Show
            when={h().events.length > 0}
            fallback={<p class="text-sm text-muted-foreground">The agent has not connected yet.</p>}
          >
            <ul class="space-y-1 text-sm">
              <For each={h().events}>
                {(e) => {
                  const view = linkEventView(e);
                  return (
                    <li class="flex items-baseline gap-2">
                      <span class="w-40 shrink-0 text-xs text-muted-foreground">
                        {formatDateTime(e.at)}
                      </span>
                      <StatusChip tone={view.tone} label={view.label} />
                      <span class="text-muted-foreground">{view.detail}</span>
                      <Show when={e.agent_version}>
                        <span class="ml-auto text-xs text-muted-foreground">
                          agent {e.agent_version}
                        </span>
                      </Show>
                    </li>
                  );
                }}
              </For>
            </ul>
          </Show>
        )}
      </Loaded>
    </Section>
  );
}

interface UninstallAnswer {
  result?: { plan: UninstallStep[]; dry_run: boolean };
  task?: unknown;
}

/** Uninstall the agent: the plan first, then the run (decision 16). */
export function UninstallDialog(props: {
  server: NodeServer;
  onClose: () => void;
  onDone: () => void;
}) {
  const [deleteWorkloads, setDeleteWorkloads] = createSignal(false);
  const [plan, setPlan] = createSignal<UninstallStep[] | null>(null);
  const [busy, setBusy] = createSignal(false);
  const request = `ui-${Date.now().toString(36)}`;
  const path = `/v1/compute/servers/${encodeURIComponent(props.server.id)}/uninstall`;
  const workloads = () => (deleteWorkloads() ? "delete" : "keep");
  const preview = async () => {
    setBusy(true);
    try {
      const answer = await api.post<UninstallAnswer>(path, {
        workloads: workloads(),
        dry_run: true,
      });
      setPlan(answer.result?.plan ?? []);
    } catch (e) {
      toast("Could not read the plan", { description: problemMessage(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  const run = async () => {
    setBusy(true);
    try {
      const answer = await api.post<UninstallAnswer>(path, { workloads: workloads(), request });
      toast(answer.result ? "The agent is uninstalled" : "The uninstall is running", {
        description: "The server stays in the list, offline, until you remove it.",
        tone: "success",
      });
      props.onDone();
      props.onClose();
    } catch (e) {
      toast("Could not uninstall", { description: problemMessage(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Uninstall the agent from ${props.server.name}`}
      description="The agent removes what it and its installer created, then itself. Read the plan first."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Show
            when={plan()}
            fallback={
              <Button loading={busy()} onClick={() => void preview()}>
                Show the plan
              </Button>
            }
          >
            <Button variant="destructive" loading={busy()} onClick={() => void run()}>
              Uninstall
            </Button>
          </Show>
        </>
      }
    >
      <div class="space-y-4">
        <Switch
          checked={deleteWorkloads()}
          onChange={(v) => {
            setDeleteWorkloads(v);
            setPlan(null);
          }}
          label="Also delete the workloads Ever One runs on it"
        />
        <Show when={deleteWorkloads()}>
          <Alert tone="danger" title="Workloads are deleted">
            Containers, networks and volumes Ever One runs on this server are removed. Their data is
            lost.
          </Alert>
        </Show>
        <Show when={plan()}>
          {(steps) => (
            <>
              <p class="text-sm">
                {uninstallSummary(steps()).removed} to remove, {uninstallSummary(steps()).left} left
                as they are.
              </p>
              <PlanPreview rows={uninstallRows(steps())} caption="the uninstall" showUnchanged />
            </>
          )}
        </Show>
      </div>
    </Dialog>
  );
}

/** Revoke the node (decisions 8a): its link closes and it can never link again. */
export function RevokeDialog(props: {
  server: NodeServer;
  onClose: () => void;
  onDone: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const run = async () => {
    setBusy(true);
    try {
      await api.post(`/v1/compute/servers/${encodeURIComponent(props.server.id)}/revoke`, {});
      toast(`${props.server.name} is revoked`, { tone: "success" });
      props.onDone();
      props.onClose();
    } catch (e) {
      toast("Could not revoke", { description: problemMessage(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Revoke ${props.server.name}?`}
      description="Its link closes now, and it can never link or get a certificate again. Revoke a machine you no longer trust; to bring it back, remove the server and add it anew."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button variant="destructive" loading={busy()} onClick={() => void run()}>
            Revoke
          </Button>
        </>
      }
    />
  );
}

interface SshView {
  ssh?: { host?: string; port?: number; user?: string } | null;
  has_key: boolean;
  public_key?: string | null;
  generated_key?: boolean;
  report?: Report | null;
  sudoers?: string | null;
}

/** Connect a server over SSH: Ever One installs the engine and the agent (decisions 4–6). */
export function SshSection(props: { server: NodeServer; manage: boolean; refetch: () => void }) {
  const base = `/v1/compute/servers/${encodeURIComponent(props.server.id)}`;
  const [view, { refetch }] = useLiveQuery(() => api.get<SshView>(`${base}/ssh`), topics);
  const [host, setHost] = createSignal("");
  const [port, setPort] = createSignal("22");
  const [user, setUser] = createSignal("root");
  const [key, setKey] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [program, setProgram] = createSignal<string | null>(null);
  const save = async () => {
    setBusy(true);
    try {
      const body: Record<string, unknown> = {
        host: host().trim(),
        port: Number(port()) || 22,
        user: user().trim(),
      };
      if (key().trim()) body.private_key = key();
      await api.put(`${base}/ssh`, body);
      setKey("");
      refetch();
    } catch (e) {
      toast("Could not save the SSH settings", { description: problemMessage(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  const bootstrap = async () => {
    setBusy(true);
    try {
      const started = await api.post<{ program: string }>(`${base}/bootstrap`, {});
      setProgram(started.program);
      toast("The bootstrap started", {
        description: "Follow it under Operations.",
        tone: "success",
      });
    } catch (e) {
      toast("Could not start the bootstrap", { description: problemMessage(e), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Section
      title="Connect over SSH"
      description="Instead of running the install command on the server, let Ever One install the engine and the agent over SSH. SSH is used only during the bootstrap; then everything goes over the agent's link."
    >
      <Loaded resource={view} subject="the SSH settings" onRetry={refetch}>
        {(v) => (
          <div class="space-y-4 text-sm">
            <Show when={v().ssh?.host}>
              <p>
                Reaches{" "}
                <span class="font-mono">{`${v().ssh?.user ?? "root"}@${v().ssh?.host}:${v().ssh?.port ?? 22}`}</span>
                {v().has_key ? " with a sealed key." : " without a key yet."}
              </p>
            </Show>
            <Show when={v().public_key && v().generated_key}>
              <div>
                <p class="mb-1">
                  Add this public key to the login user's{" "}
                  <span class="font-mono">~/.ssh/authorized_keys</span>, then start the bootstrap:
                </p>
                <Copyable value={v().public_key ?? ""} label="Copy the public key" />
              </div>
            </Show>
            <Show when={v().sudoers}>
              {(rule) => (
                <div>
                  <p class="mb-1">
                    For a user who is not root, the bootstrap needs this sudoers drop-in (remove it
                    once the agent is linked):
                  </p>
                  <Copyable value={rule()} label="Copy the sudoers line" />
                </div>
              )}
            </Show>
            <Show when={(v().report?.findings ?? []).length > 0}>
              <div>
                <p class="mb-1 font-medium">Last validation</p>
                <ul class="space-y-1">
                  <For each={v().report?.findings ?? []}>
                    {(c) => {
                      const check = checkView(c);
                      return (
                        <li>
                          <StatusChip tone={check.tone} label={c.status} /> {check.label}
                          <Show when={c.fix}>
                            <span class="block text-xs text-muted-foreground">{c.fix}</span>
                          </Show>
                        </li>
                      );
                    }}
                  </For>
                </ul>
              </div>
            </Show>
            <Show when={props.manage}>
              <div class="grid gap-3 sm:grid-cols-[2fr_1fr_1fr]">
                <Field label="Host" for="ssh-host">
                  <Input
                    id="ssh-host"
                    placeholder="203.0.113.10 or host.example.com"
                    value={host()}
                    onInput={(e) => setHost(e.currentTarget.value)}
                  />
                </Field>
                <Field label="Port" for="ssh-port">
                  <Input
                    id="ssh-port"
                    inputmode="numeric"
                    value={port()}
                    onInput={(e) => setPort(e.currentTarget.value)}
                  />
                </Field>
                <Field label="User" for="ssh-user">
                  <Input
                    id="ssh-user"
                    value={user()}
                    onInput={(e) => setUser(e.currentTarget.value)}
                  />
                </Field>
              </div>
              <Field
                label="Private key"
                for="ssh-key"
                hint="Ed25519 or ECDSA, without a passphrase. Leave empty to have Ever One generate a key; it is sealed and never shown again."
              >
                <Textarea
                  id="ssh-key"
                  rows={3}
                  class="font-mono"
                  value={key()}
                  onInput={(e) => setKey(e.currentTarget.value)}
                />
              </Field>
              <div class="flex gap-2">
                <Button
                  variant="secondary"
                  loading={busy()}
                  disabled={!host().trim()}
                  onClick={() => void save()}
                >
                  Save SSH settings
                </Button>
                <Button loading={busy()} disabled={!v().ssh?.host} onClick={() => void bootstrap()}>
                  Start the bootstrap
                </Button>
              </div>
              <Show when={program()}>
                {(id) => (
                  <p>
                    <A
                      href={`/operations/${encodeURIComponent(id())}`}
                      class="font-medium underline"
                    >
                      Follow the bootstrap
                    </A>{" "}
                    <StatusChip domain="program" state="running" />
                  </p>
                )}
              </Show>
            </Show>
          </div>
        )}
      </Loaded>
    </Section>
  );
}
