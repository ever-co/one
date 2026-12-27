import {
  A,
  api,
  can,
  installedPlugins,
  serverSectionsFor,
  useBreadcrumb,
  useLiveQuery,
  useNavigate,
  useParams,
} from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  buttonVariants,
  type Column,
  Copyable,
  DataTable,
  EmptyState,
  formatDateTime,
  Loaded,
  PageHeader,
  Section,
  StatusChip,
} from "@ever-one/ui";
import Ban from "lucide-solid/icons/ban";
import KeyRound from "lucide-solid/icons/key-round";
import PackageX from "lucide-solid/icons/package-x";
import ServerIcon from "lucide-solid/icons/server";
import Trash from "lucide-solid/icons/trash";
import { createMemo, createSignal, For, type JSX, Show } from "solid-js";
import { Dynamic } from "solid-js/web";
import {
  atProvider,
  factRows,
  hostname,
  kindView,
  linkView,
  machine,
  placement,
  type Server,
  seen,
  statusTone,
  statusView,
} from "../model";
import { StatusDot, useServerActions } from "../servers";
import { topics } from "../shared";
import { healthView, labelList, type Target } from "../targets";
import { useTeamCompute } from "../team-data";
import { ContainersSection } from "./server-containers";
import {
  HealthSection,
  IdentityRow,
  LabelsSection,
  LinkHistorySection,
  type NodeServer,
  RevokeDialog,
  SshSection,
  UninstallDialog,
} from "./server-node";

/** A task as the server page reads it from `GET /v1/tasks`. */
interface Task {
  id: string;
  purpose?: string;
  state: string;
  runner?: string | null;
  project_id?: string | null;
  created_at: string;
  ended_at?: string | null;
}

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <>
      <dt class="text-muted-foreground">{props.label}</dt>
      <dd class="min-w-0 break-words">{props.children}</dd>
    </>
  );
}

/** What a task was for, in words: `build`, `framework plugin change`. */
const purposeWords = (purpose: string | undefined) =>
  purpose ? purpose.replace(/[._-]+/g, " ") : "Task";

/** The jobs the server ran, from the team's newest tasks (the API keeps the 50 newest). */
function Jobs(props: { server: Server }) {
  const [tasks, { refetch }] = useLiveQuery(() => api.get<Task[]>("/v1/tasks"), topics);
  const columns: Column<Task>[] = [
    {
      id: "task",
      header: "Task",
      card: "title",
      sortBy: (t) => purposeWords(t.purpose),
      cell: (t) => (
        <A
          href={`/builds?task=${encodeURIComponent(t.id)}`}
          class="font-medium hover:text-primary hover:underline"
        >
          {purposeWords(t.purpose)}
        </A>
      ),
    },
    {
      id: "state",
      header: "State",
      sortBy: (t) => t.state,
      cell: (t) => <StatusChip domain="build" state={t.state} />,
    },
    {
      id: "started",
      header: "Started",
      align: "right",
      class: "whitespace-nowrap text-muted-foreground",
      sortBy: (t) => Date.parse(t.created_at),
      sortFirst: "desc",
      cell: (t) => formatDateTime(t.created_at),
    },
  ];
  return (
    <Section
      title="Jobs it ran"
      description="Builds and other tasks this server ran as a runner, from the team's 50 newest."
    >
      <Loaded resource={tasks} subject="the team's tasks" onRetry={refetch}>
        {(list) => {
          const mine = () => list().filter((t) => t.runner === props.server.runner);
          return (
            <Show
              when={mine().length > 0}
              fallback={
                <p class="text-sm text-muted-foreground">
                  None of the team's 50 newest tasks ran on this server.
                </p>
              }
            >
              <DataTable
                rows={mine()}
                columns={columns}
                caption={`Tasks ${props.server.name} ran, newest first`}
              />
            </Show>
          );
        }}
      </Loaded>
    </Section>
  );
}

/** The server as a target: its health and labels (spec 025 decision 5: a server is a node target). */
function AsTarget(props: { server: Server }) {
  const [targets, { refetch }] = useLiveQuery(
    () => api.get<Target[]>("/v1/compute/targets"),
    topics,
  );
  return (
    <Section
      title="As a target"
      description="Resources are placed on the server through its node target, made and removed with it."
    >
      <Loaded resource={targets} subject="targets" onRetry={refetch}>
        {(list) => (
          <Show
            when={list().find(
              (t) =>
                t.server === props.server.id ||
                (t.kind === "node" && t.labels?.["ever.server"] === props.server.id),
            )}
            fallback={
              <p class="text-sm text-muted-foreground">
                No target is listed for this server, so resources cannot be placed on it yet.
              </p>
            }
          >
            {(t) => (
              <dl class="grid grid-cols-[minmax(7rem,auto)_1fr] gap-x-4 gap-y-2 text-sm">
                <Row label="Target">
                  <A
                    href="/infrastructure/targets"
                    class="font-medium text-primary hover:underline"
                  >
                    {t().name}
                  </A>
                  <span class="ml-2 font-mono text-xs text-muted-foreground">{t().id}</span>
                </Row>
                <Row label="Health">
                  <StatusChip
                    tone={statusTone(healthView(t().health).tone)}
                    label={healthView(t().health).label}
                  />
                  <Show when={t().health_at}>
                    {(at) => (
                      <span class="ml-2 text-xs text-muted-foreground">
                        checked {formatDateTime(at())}
                      </span>
                    )}
                  </Show>
                </Row>
                <Row label="Labels">
                  <Show
                    when={labelList(t().labels ?? {}).length > 0}
                    fallback={<span class="text-muted-foreground">None</span>}
                  >
                    <span class="flex flex-wrap gap-1">
                      <For each={labelList(t().labels ?? {})}>
                        {(label) => <Badge class="font-mono">{label}</Badge>}
                      </For>
                    </span>
                  </Show>
                </Row>
              </dl>
            )}
          </Show>
        )}
      </Loaded>
    </Section>
  );
}

// ── /infrastructure/servers/:serverId ───────────────────────────────────────

/** One server: its connection, its host, its target, the jobs it ran, and what can be done to it. */
export default function ServerPage() {
  const params = useParams<{ serverId: string }>();
  const navigate = useNavigate();
  const team = useTeamCompute();
  const manage = () => can("compute:manage");
  const server = createMemo(
    () => team.servers.list().find((s) => s.id === params.serverId) as NodeServer | undefined,
  );
  const [nodeDialog, setNodeDialog] = createSignal<"uninstall" | "revoke" | null>(null);
  useBreadcrumb(() => [{ label: server()?.name ?? params.serverId }]);
  const actions = useServerActions({
    clouds: team.cloudList,
    teamRunner: team.teamRunner,
    refetch: () => team.servers.refetch(),
    onRunnerChanged: team.refetchView,
    onRemoved: () => navigate("/infrastructure/servers"),
  });

  return (
    <>
      <Loaded
        resource={team.servers.servers}
        subject="servers"
        onRetry={team.servers.refetch}
        problemLevel={1}
      >
        {() => (
          <Show
            when={server()}
            fallback={
              <EmptyState
                level={1}
                icon={<ServerIcon class="h-5 w-5" />}
                title="Server not found"
                description="It may have been removed, or it belongs to another team."
                action={
                  <A
                    href="/infrastructure/servers"
                    class={buttonVariants({ variant: "secondary" })}
                  >
                    All servers
                  </A>
                }
              />
            }
          >
            {(s) => {
              const isTeamRunner = () => team.teamRunner() === s().runner;
              const link = () => linkView(s().link);
              const facts = () => factRows(s().facts);
              return (
                <>
                  <PageHeader
                    docs="platform/compute"
                    title={s().name}
                    description={[kindView(s().kind).label, placement(s(), team.cloudList())]
                      .filter(Boolean)
                      .join(" · ")}
                    icon={<ServerIcon class="h-4 w-4" />}
                    actions={
                      <Show when={manage()}>
                        <Show when={!isTeamRunner()}>
                          <Button
                            variant="secondary"
                            loading={actions.using() === s().id}
                            onClick={() => void actions.use(s())}
                          >
                            Use as team runner
                          </Button>
                        </Show>
                        <Button variant="ghost" onClick={() => actions.rotate(s())}>
                          <KeyRound class="h-4 w-4" /> Rotate token
                        </Button>
                        <Show when={s().link?.mode && s().link?.mode !== "offline"}>
                          <Button variant="ghost" onClick={() => setNodeDialog("uninstall")}>
                            <PackageX class="h-4 w-4" /> Uninstall agent
                          </Button>
                        </Show>
                        <Show when={!s().identity?.revoked_at}>
                          <Button variant="ghost" onClick={() => setNodeDialog("revoke")}>
                            <Ban class="h-4 w-4" /> Revoke
                          </Button>
                        </Show>
                        <Button variant="destructive" onClick={() => actions.remove(s())}>
                          <Trash class="h-4 w-4" /> Remove
                        </Button>
                      </Show>
                    }
                  />

                  <Section title="Connection">
                    <dl class="grid grid-cols-[minmax(7rem,auto)_1fr] gap-x-4 gap-y-2 text-sm">
                      <Row label="Status">
                        <span class="inline-flex items-center gap-2">
                          <StatusDot status={s().status} />
                          {statusView(s().status).label}
                          <Show when={isTeamRunner()}>
                            <Badge tone="primary">Team runner</Badge>
                          </Show>
                        </span>
                      </Row>
                      <Row label="Last seen">
                        {seen(s().last_seen_at, team.servers.now())}
                        <Show when={s().last_seen_at}>
                          {(at) => (
                            <span class="ml-2 text-xs text-muted-foreground">
                              {formatDateTime(at())}
                            </span>
                          )}
                        </Show>
                      </Row>
                      <Row label="Link">
                        {link().label}
                        <Show when={s().link?.since && s().link?.mode !== "offline"}>
                          {" "}
                          since {formatDateTime(s().link?.since)}
                        </Show>
                        <span class="block text-xs text-muted-foreground">{link().detail}</span>
                      </Row>
                      <IdentityRow server={s()} />
                      <Row label="Agent">
                        {s().link?.agent_version ?? s().info?.version ?? (
                          <span class="text-muted-foreground">Not reported</span>
                        )}
                      </Row>
                      <Show when={s().ipv4}>
                        <Row label="Address">
                          <span class="font-mono">{s().ipv4}</span>
                        </Row>
                      </Show>
                      <Row label="Runner id">
                        <Copyable value={s().runner} label="Copy the runner id" />
                      </Row>
                      <Row label="Server id">
                        <Copyable value={s().id} label="Copy the server id" />
                      </Row>
                      <Show when={atProvider(s(), team.cloudList())}>
                        {(where) => (
                          <Row label="At the provider">
                            <span class="font-mono">{where()}</span>
                          </Row>
                        )}
                      </Show>
                      <Row label="Added">{formatDateTime(s().created_at)}</Row>
                    </dl>
                  </Section>

                  <Section
                    title="Host"
                    description="What the agent reported about the machine when it last connected."
                  >
                    <Show
                      when={facts().length > 0}
                      fallback={
                        <p class="text-sm text-muted-foreground">
                          {machine(s().info) ||
                            (s().status === "pending"
                              ? "Nothing yet: the agent reports its host when it first connects."
                              : "Its agent has not reported its host; older agents do not.")}
                          <Show when={hostname(s().info)}>
                            {(h) => <span class="block font-mono">{h()}</span>}
                          </Show>
                        </p>
                      }
                    >
                      <dl class="grid grid-cols-[minmax(7rem,auto)_1fr] gap-x-4 gap-y-2 text-sm">
                        <Show when={s().facts?.hostname}>
                          {(h) => (
                            <Row label="Host name">
                              <span class="font-mono">{h()}</span>
                            </Row>
                          )}
                        </Show>
                        <For each={facts()}>
                          {(row) => <Row label={row.label}>{row.value}</Row>}
                        </For>
                      </dl>
                    </Show>
                  </Section>

                  <HealthSection server={s()} />
                  <LabelsSection
                    server={s()}
                    manage={manage()}
                    refetch={() => team.servers.refetch()}
                  />
                  <LinkHistorySection server={s()} />
                  <Show when={s().link?.mode && s().link?.mode !== "offline"}>
                    <ContainersSection server={s()} />
                  </Show>
                  <Show when={manage() && s().kind === "byo"}>
                    <SshSection
                      server={s()}
                      manage={manage()}
                      refetch={() => team.servers.refetch()}
                    />
                  </Show>
                  <Show when={nodeDialog() === "uninstall"}>
                    <UninstallDialog
                      server={s()}
                      onClose={() => setNodeDialog(null)}
                      onDone={() => team.servers.refetch()}
                    />
                  </Show>
                  <Show when={nodeDialog() === "revoke"}>
                    <RevokeDialog
                      server={s()}
                      onClose={() => setNodeDialog(null)}
                      onDone={() => team.servers.refetch()}
                    />
                  </Show>
                  <AsTarget server={s()} />
                  <Jobs server={s()} />
                  {/* Other plugins' views of this server (H59: what discovery found on it). */}
                  <For each={serverSectionsFor(installedPlugins(), can)}>
                    {(section) => <Dynamic component={section.component} server={s()} />}
                  </For>
                </>
              );
            }}
          </Show>
        )}
      </Loaded>
      {/* Outside the page's content: a removal's dialog outlives the server it removes. */}
      {actions.dialogs}
    </>
  );
}
