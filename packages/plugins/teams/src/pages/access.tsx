/**
 * Team settings → Access, Groups and Service accounts (spec 044): role bindings as a matrix of who
 * × where, the "Why?" check (`access.check`), groups and their members, service accounts and their
 * deploy tokens. Reading takes `access:read`; changing takes `access:manage`, and the API refuses a
 * grant its maker does not hold there.
 */
import { api, can, me, useLiveQuery } from "@ever-one/plugin-sdk";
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
  StatusChip,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import { createMemo, createResource, createSignal, For, type JSX, Show } from "solid-js";
import { act, type Member, message, type Roles, teamPath } from "../shared";

type Ref = Record<string, string | boolean>;

interface Binding {
  id: string;
  subject: Record<string, string>;
  grant: Record<string, string>;
  scope: Ref;
  source: string;
  expires_at: string | null;
}

interface Group {
  id: string;
  name: string;
  description: string | null;
  sso_group: string | null;
  member_count: number;
}

interface ServiceAccount {
  id: string;
  name: string;
  tokens: number;
  created_at: string;
}

interface Token {
  id: string;
  name: string;
  prefix: string;
  expires_at: string | null;
  paused_at: string | null;
  last_used_at: string | null;
}

interface Project {
  id: string;
  slug: string;
  name: string;
}

interface Environment {
  id: string;
  name: string;
  protected?: boolean;
}

interface Checked {
  allowed: boolean;
  because: string;
  holders?: { account: string; name: string; via: string }[];
  holders_total?: number;
}

const PRESETS = [
  "viewer",
  "developer",
  "deployer",
  "operator",
  "admin",
  "app-operator",
  "app-user",
];
const LEVELS = ["view", "view-sensitive", "deploy", "write", "delete", "admin"];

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

/** A member as people see them: their name, or their address before they set one. */
const shown = (m: Member | undefined) => (m ? m.name || m.email : undefined);

/** The team's people, groups, service accounts and projects, for names and pickers. */
function useDirectory() {
  const [members] = createResource(() => api.get<Member[]>(teamPath("/members")));
  const [groups, { refetch: refetchGroups }] = createResource(() =>
    api.get<Group[]>(teamPath("/groups")),
  );
  const [robots, { refetch: refetchRobots }] = createResource(() =>
    api.get<ServiceAccount[]>(teamPath("/service-accounts")),
  );
  const [projects] = createResource(() =>
    api.get<{ projects: Project[] }>("/v1/projects").then((r) => r.projects),
  );
  const accountName = (id: string) =>
    shown(members()?.find((m) => m.account_id === id)) ??
    (robots()?.find((r) => r.id === id)
      ? `service:${robots()?.find((r) => r.id === id)?.name}`
      : id);
  const groupName = (id: string) => groups()?.find((g) => g.id === id)?.name ?? id;
  const projectName = (id: string) => projects()?.find((p) => p.id === id)?.name ?? id;
  return {
    members,
    groups,
    robots,
    projects,
    refetchGroups,
    refetchRobots,
    accountName,
    groupName,
    projectName,
  };
}

type Directory = ReturnType<typeof useDirectory>;

function subjectLabel(dir: Directory, subject: Record<string, string>): string {
  if (subject.group) return `group ${dir.groupName(subject.group)}`;
  if (subject.account) return dir.accountName(subject.account);
  return Object.values(subject)[0] ?? "?";
}

function grantLabel(grant: Record<string, string>): string {
  const [kind, name] = Object.entries(grant)[0] ?? ["", ""];
  return kind === "role" ? `role ${name}` : name;
}

/** Environments by id, for the projects the bindings name. */
function useEnvironments(dir: Directory, ids: () => string[]) {
  const [envs] = createResource(
    () => ({ ids: ids(), projects: dir.projects() ?? [] }),
    async ({ ids, projects }) => {
      const out = new Map<string, Environment>();
      await Promise.all(
        projects
          .filter((p) => ids.includes(p.id))
          .map(async (p) => {
            try {
              const list = await api.get<Environment[]>(
                `/v1/resources/environments?project=${encodeURIComponent(p.slug)}`,
              );
              for (const e of list) out.set(e.id, e);
            } catch {
              // A project the reader cannot list shows its environments by id.
            }
          }),
      );
      return out;
    },
  );
  return (id: string) => envs()?.get(id)?.name ?? id;
}

/** Where a binding applies: the project it is in (its column) and what inside it. */
function placeOf(scope: Ref): { column: string; inside: string | null } {
  if (scope.workspace) return { column: "workspace", inside: null };
  if (typeof scope.target === "string")
    return { column: "targets", inside: `target ${scope.target}` };
  const project = typeof scope.project === "string" ? scope.project : "?";
  if (typeof scope.resource === "string")
    return { column: project, inside: `resource:${scope.resource}` };
  if (typeof scope.environment === "string")
    return { column: project, inside: `env:${scope.environment}` };
  return { column: project, inside: null };
}

// ── Access ──────────────────────────────────────────────────────────────────

export function AccessPanel(props: { topics: () => string[] }) {
  const dir = useDirectory();
  // `access.changed` on the team's topic: someone else's change shows at once.
  const [bindings, { refetch }] = useLiveQuery(
    () => api.get<Binding[]>(teamPath("/bindings")),
    props.topics,
  );
  const manage = () => can("access:manage");
  const projectsUsed = createMemo(() => [
    ...new Set(
      (bindings() ?? [])
        .map((b) => placeOf(b.scope).column)
        .filter((c) => c !== "workspace" && c !== "targets"),
    ),
  ]);
  const envName = useEnvironments(dir, projectsUsed);
  const columns = createMemo(() => {
    const used = new Set((bindings() ?? []).map((b) => placeOf(b.scope).column));
    return [
      ...(used.has("workspace") ? ["workspace"] : []),
      ...projectsUsed(),
      ...(used.has("targets") ? ["targets"] : []),
    ];
  });
  const rows = createMemo(() => {
    const out = new Map<string, Binding[]>();
    for (const b of bindings() ?? []) {
      const key = JSON.stringify(b.subject);
      out.set(key, [...(out.get(key) ?? []), b]);
    }
    return [...out.entries()];
  });
  const columnLabel = (c: string) =>
    c === "workspace" ? "Whole team" : c === "targets" ? "Servers" : dir.projectName(c);
  const chip = (b: Binding) => {
    const { inside } = placeOf(b.scope);
    const where = inside?.startsWith("env:")
      ? `${envName(inside.slice(4))}: `
      : inside?.startsWith("resource:")
        ? "one resource: "
        : inside
          ? `${inside}: `
          : "";
    return `${where}${grantLabel(b.grant)}`;
  };
  const [adding, setAdding] = createSignal(false);
  const remove = async (b: Binding) => {
    if (
      await act("Could not remove the binding", () => api.delete(teamPath(`/bindings/${b.id}`)))
    ) {
      toast("Binding removed");
      void refetch();
    }
  };

  return (
    <>
      <Panel
        title="Who can do what, where"
        description="A team role applies everywhere. A binding gives someone more on one project, environment, resource or server, and nowhere else."
      >
        <div class="mb-4 flex justify-end">
          <Button
            variant="secondary"
            size="sm"
            disabled={!manage()}
            onClick={() => setAdding(true)}
          >
            Add a binding
          </Button>
        </div>
        <Show
          when={(bindings() ?? []).length > 0}
          fallback={
            <EmptyState
              title="No bindings yet"
              description="Everyone has their team role only. Add a binding to let a guest or a service account work on one project."
            />
          }
        >
          <div class="overflow-x-auto">
            <Table>
              <THead>
                <tr>
                  <Th>Who</Th>
                  <For each={columns()}>{(c) => <Th>{columnLabel(c)}</Th>}</For>
                </tr>
              </THead>
              <tbody>
                <For each={rows()}>
                  {([, held]) => (
                    <Tr>
                      <Td class="font-medium">{subjectLabel(dir, held[0]?.subject ?? {})}</Td>
                      <For each={columns()}>
                        {(c) => (
                          <Td>
                            <div class="flex flex-wrap gap-1">
                              <For each={held.filter((b) => placeOf(b.scope).column === c)}>
                                {(b) => (
                                  <span class="inline-flex items-center gap-1">
                                    <Badge tone="neutral">
                                      {chip(b)}
                                      <Show when={manage()}>
                                        <button
                                          type="button"
                                          class="ml-1 text-muted-foreground hover:text-foreground"
                                          aria-label={`Remove ${chip(b)} from ${subjectLabel(dir, b.subject)}`}
                                          onClick={() => void remove(b)}
                                        >
                                          ×
                                        </button>
                                      </Show>
                                    </Badge>
                                    <Show when={b.source === "support"}>
                                      <StatusChip tone="warning" label="Support" />
                                    </Show>
                                  </span>
                                )}
                              </For>
                            </div>
                          </Td>
                        )}
                      </For>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </div>
          <p class="mt-3 text-xs text-muted-foreground">
            Bindings marked Support come from a support grant and end by themselves.
          </p>
        </Show>
      </Panel>
      <WhyPanel dir={dir} />
      <AddBinding
        open={adding()}
        onClose={() => setAdding(false)}
        onAdded={() => void refetch()}
        dir={dir}
      />
    </>
  );
}

/** Project and environment pickers; an empty project is the whole team. */
function Where(props: {
  dir: Directory;
  project: string;
  environment: string;
  onProject: (id: string) => void;
  onEnvironment: (id: string) => void;
  id: string;
}) {
  const [envs] = createResource(
    () => props.dir.projects()?.find((p) => p.id === props.project)?.slug,
    (slug) =>
      api.get<Environment[]>(`/v1/resources/environments?project=${encodeURIComponent(slug)}`),
  );
  return (
    <div class="grid gap-3 sm:grid-cols-2">
      <Field label="Project" for={`${props.id}-project`}>
        <NativeSelect
          id={`${props.id}-project`}
          value={props.project}
          onChange={(e) => {
            props.onProject(e.currentTarget.value);
            props.onEnvironment("");
          }}
        >
          <option value="">The whole team</option>
          <For each={props.dir.projects()}>{(p) => <option value={p.id}>{p.name}</option>}</For>
        </NativeSelect>
      </Field>
      <Field label="Environment" for={`${props.id}-environment`}>
        <NativeSelect
          id={`${props.id}-environment`}
          value={props.environment}
          disabled={!props.project}
          onChange={(e) => props.onEnvironment(e.currentTarget.value)}
        >
          <option value="">Every environment</option>
          <For each={envs()}>
            {(e) => (
              <option value={e.id}>
                {e.name}
                {e.protected ? " (protected)" : ""}
              </option>
            )}
          </For>
        </NativeSelect>
      </Field>
    </div>
  );
}

const scopeOf = (project: string, environment: string): Ref =>
  environment ? { environment } : project ? { project } : { workspace: true };

function AddBinding(props: {
  open: boolean;
  onClose: () => void;
  onAdded: () => void;
  dir: Directory;
}) {
  const [roles] = createResource(() => api.get<Roles>(teamPath("/roles")));
  const [who, setWho] = createSignal("");
  const [what, setWhat] = createSignal("preset:developer");
  const [project, setProject] = createSignal("");
  const [environment, setEnvironment] = createSignal("");
  const [until, setUntil] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const pair = (value: string): Record<string, string> => {
    const at = value.indexOf(":");
    return { [value.slice(0, at)]: value.slice(at + 1) };
  };
  const save = async () => {
    setBusy(true);
    const body: Record<string, unknown> = {
      subject: pair(who()),
      grant: pair(what()),
      scope: scopeOf(project(), environment()),
    };
    if (until()) body.expires_at = `${until()}T23:59:59Z`;
    const ok = await act("Could not add the binding", () => api.post(teamPath("/bindings"), body));
    setBusy(false);
    if (ok) {
      toast("Binding added");
      props.onAdded();
      props.onClose();
    }
  };
  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => !open && props.onClose()}
      title="Add a binding"
      description="You can only grant what you hold there yourself."
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Cancel
          </Button>
          <Button disabled={busy() || !who()} onClick={save}>
            Add
          </Button>
        </>
      }
    >
      <div class="space-y-4">
        <Field label="Who" for="bind-who">
          <NativeSelect id="bind-who" value={who()} onChange={(e) => setWho(e.currentTarget.value)}>
            <option value="">Choose…</option>
            <optgroup label="Members">
              <For each={props.dir.members()}>
                {(m) => <option value={`account:${m.account_id}`}>{shown(m)}</option>}
              </For>
            </optgroup>
            <optgroup label="Service accounts">
              <For each={props.dir.robots()}>
                {(r) => <option value={`service_account:${r.name}`}>{r.name}</option>}
              </For>
            </optgroup>
            <optgroup label="Groups">
              <For each={props.dir.groups()}>
                {(g) => <option value={`group:${g.id}`}>{g.name}</option>}
              </For>
            </optgroup>
          </NativeSelect>
        </Field>
        <Field label="What" for="bind-what">
          <NativeSelect
            id="bind-what"
            value={what()}
            onChange={(e) => setWhat(e.currentTarget.value)}
          >
            <optgroup label="Presets">
              <For each={PRESETS}>{(p) => <option value={`preset:${p}`}>{p}</option>}</For>
            </optgroup>
            <optgroup label="Levels">
              <For each={LEVELS}>{(l) => <option value={`level:${l}`}>{l}</option>}</For>
            </optgroup>
            <optgroup label="Custom roles">
              <For each={roles()?.roles.filter((r) => !r.base)}>
                {(r) => <option value={`role:${r.name}`}>{r.label ?? r.name}</option>}
              </For>
            </optgroup>
          </NativeSelect>
        </Field>
        <Where
          id="bind"
          dir={props.dir}
          project={project()}
          environment={environment()}
          onProject={setProject}
          onEnvironment={setEnvironment}
        />
        <Field label="Until (optional)" for="bind-until">
          <Input
            id="bind-until"
            type="date"
            value={until()}
            onInput={(e) => setUntil(e.currentTarget.value)}
          />
        </Field>
      </div>
    </Dialog>
  );
}

function WhyPanel(props: { dir: Directory }) {
  const [roles] = createResource(() => api.get<Roles>(teamPath("/roles")));
  const [permission, setPermission] = createSignal("");
  const [who, setWho] = createSignal("");
  const [project, setProject] = createSignal("");
  const [environment, setEnvironment] = createSignal("");
  const [answer, setAnswer] = createSignal<Checked | null>(null);
  const [busy, setBusy] = createSignal(false);
  const ask = async () => {
    setBusy(true);
    setAnswer(null);
    const body: Record<string, unknown> = {
      permission: permission().trim(),
      scope: scopeOf(project(), environment()),
    };
    if (who())
      body.subject = who().startsWith("service:")
        ? { service_account: who().slice(8) }
        : { account: who() };
    try {
      setAnswer(await api.post<Checked>(teamPath("/access/check"), body));
    } catch (error) {
      toast("Could not check", { description: message(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Panel
      title="Why?"
      description="Ask whether someone holds a permission somewhere: the role or binding that allows it, or who holds what is missing."
    >
      <div class="space-y-4">
        <div class="grid gap-3 sm:grid-cols-2">
          <Field label="Permission" for="why-permission">
            <Input
              id="why-permission"
              list="why-permissions"
              placeholder="deployments:create"
              value={permission()}
              onInput={(e) => setPermission(e.currentTarget.value)}
            />
            <datalist id="why-permissions">
              <For each={roles()?.catalog}>{(t) => <option value={t} />}</For>
            </datalist>
          </Field>
          <Field label="Who" for="why-who">
            <NativeSelect
              id="why-who"
              value={who()}
              onChange={(e) => setWho(e.currentTarget.value)}
            >
              <option value="">Me ({me()?.account.name || me()?.account.email || "you"})</option>
              <For each={props.dir.members()?.filter((m) => m.account_id !== me()?.account.id)}>
                {(m) => <option value={m.account_id}>{shown(m)}</option>}
              </For>
              <For each={props.dir.robots()}>
                {(r) => <option value={`service:${r.name}`}>{r.name} (service account)</option>}
              </For>
            </NativeSelect>
          </Field>
        </div>
        <Where
          id="why"
          dir={props.dir}
          project={project()}
          environment={environment()}
          onProject={setProject}
          onEnvironment={setEnvironment}
        />
        <div class="flex justify-end">
          <Button variant="secondary" disabled={busy() || !permission().trim()} onClick={ask}>
            Check
          </Button>
        </div>
        <Show when={answer()}>
          {(a) => (
            <Alert
              tone={a().allowed ? "success" : "warning"}
              title={a().allowed ? "Allowed" : "Not allowed"}
            >
              <p class="mt-1">{a().because}</p>
              <Show when={(a().holders_total ?? 0) > (a().holders?.length ?? 0)}>
                <p class="mt-1 text-xs">
                  {a().holders_total} hold it in all; the first {a().holders?.length} are named.
                </p>
              </Show>
            </Alert>
          )}
        </Show>
      </div>
    </Panel>
  );
}

// ── Groups ──────────────────────────────────────────────────────────────────

export function GroupsPanel() {
  const dir = useDirectory();
  const manage = () => can("access:manage");
  const [creating, setCreating] = createSignal(false);
  const [name, setName] = createSignal("");
  const [description, setDescription] = createSignal("");
  const [ssoGroup, setSsoGroup] = createSignal("");
  const [open, setOpen] = createSignal<Group | null>(null);
  const create = async () => {
    const body: Record<string, string> = { name: name().trim() };
    if (description().trim()) body.description = description().trim();
    if (ssoGroup().trim()) body.sso_group = ssoGroup().trim();
    if (await act("Could not create the group", () => api.post(teamPath("/groups"), body))) {
      setCreating(false);
      setName("");
      setDescription("");
      setSsoGroup("");
      void dir.refetchGroups();
    }
  };
  const remove = async (g: Group) => {
    if (await act("Could not delete the group", () => api.delete(teamPath(`/groups/${g.id}`)))) {
      toast(`Group ${g.name} deleted, with its bindings`);
      void dir.refetchGroups();
    }
  };
  return (
    <Panel
      title="Groups"
      description="A binding on a group covers everyone in it. With single sign-on, a group can follow one of your identity provider's groups."
    >
      <div class="mb-4 flex justify-end">
        <Button
          variant="secondary"
          size="sm"
          disabled={!manage()}
          onClick={() => setCreating(true)}
        >
          New group
        </Button>
      </div>
      <Show when={(dir.groups() ?? []).length > 0} fallback={<EmptyState title="No groups yet" />}>
        <Table>
          <THead>
            <tr>
              <Th>Name</Th>
              <Th>Members</Th>
              <Th>Identity provider group</Th>
              <Th align="right">
                <span class="sr-only">Actions</span>
              </Th>
            </tr>
          </THead>
          <tbody>
            <For each={dir.groups()}>
              {(g) => (
                <Tr>
                  <Td class="font-medium">
                    {g.name}
                    <Show when={g.description}>
                      <span class="block text-xs font-normal text-muted-foreground">
                        {g.description}
                      </span>
                    </Show>
                  </Td>
                  <Td>{g.member_count}</Td>
                  <Td class="text-muted-foreground">{g.sso_group ?? "—"}</Td>
                  <Td align="right">
                    <Button size="sm" variant="ghost" onClick={() => setOpen(g)}>
                      Members
                    </Button>
                    <Show when={manage()}>
                      <Button size="sm" variant="ghost" onClick={() => void remove(g)}>
                        Delete
                      </Button>
                    </Show>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
      <Dialog
        open={creating()}
        onOpenChange={setCreating}
        title="New group"
        footer={
          <>
            <Button variant="secondary" onClick={() => setCreating(false)}>
              Cancel
            </Button>
            <Button disabled={!/^[a-z][a-z0-9-]{0,40}$/.test(name().trim())} onClick={create}>
              Create
            </Button>
          </>
        }
      >
        <div class="space-y-4">
          <Field label="Name" for="group-name" hint="Lowercase letters, digits and dashes.">
            <Input
              id="group-name"
              placeholder="release"
              value={name()}
              onInput={(e) => setName(e.currentTarget.value)}
            />
          </Field>
          <Field label="Description (optional)" for="group-description">
            <Input
              id="group-description"
              value={description()}
              onInput={(e) => setDescription(e.currentTarget.value)}
            />
          </Field>
          <Field label="Identity provider group (optional)" for="group-sso">
            <Input
              id="group-sso"
              placeholder="engineering-release"
              value={ssoGroup()}
              onInput={(e) => setSsoGroup(e.currentTarget.value)}
            />
          </Field>
        </div>
      </Dialog>
      <Show when={open()}>
        {(g) => (
          <GroupMembers
            group={g()}
            dir={dir}
            onClose={() => {
              setOpen(null);
              void dir.refetchGroups();
            }}
          />
        )}
      </Show>
    </Panel>
  );
}

function GroupMembers(props: { group: Group; dir: Directory; onClose: () => void }) {
  const [members, { refetch }] = createResource(() =>
    api.get<{ account_id: string; sources: string[] }[]>(
      teamPath(`/groups/${props.group.id}/members`),
    ),
  );
  const [adding, setAdding] = createSignal("");
  const manage = () => can("access:manage");
  const add = async () => {
    const value = adding();
    const body = value.startsWith("service:")
      ? { service_account: value.slice(8) }
      : { account: value };
    if (
      await act("Could not add them", () =>
        api.post(teamPath(`/groups/${props.group.id}/members`), body),
      )
    ) {
      setAdding("");
      void refetch();
    }
  };
  const remove = async (account: string) => {
    if (
      await act("Could not take them out", () =>
        api.delete(teamPath(`/groups/${props.group.id}/members/${account}`)),
      )
    ) {
      void refetch();
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Group ${props.group.name}`}
      description="Members added by hand stay; those from the identity provider follow its group at each sign-in."
      footer={
        <Button variant="secondary" onClick={props.onClose}>
          Done
        </Button>
      }
    >
      <div class="space-y-4">
        <Show when={(members() ?? []).length > 0} fallback={<p class="text-sm">Nobody yet.</p>}>
          <ul class="divide-y divide-border text-sm">
            <For each={members()}>
              {(m) => (
                <li class="flex items-center justify-between gap-2 py-2">
                  <span>
                    {props.dir.accountName(m.account_id)}
                    <Show when={m.sources.includes("sso")}>
                      <Badge tone="neutral" class="ml-2">
                        from SSO
                      </Badge>
                    </Show>
                  </span>
                  <Show when={manage() && m.sources.includes("manual")}>
                    <Button size="sm" variant="ghost" onClick={() => void remove(m.account_id)}>
                      Remove
                    </Button>
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </Show>
        <Show when={manage()}>
          <div class="flex gap-2">
            <NativeSelect
              aria-label="Add to the group"
              value={adding()}
              onChange={(e) => setAdding(e.currentTarget.value)}
            >
              <option value="">Add someone…</option>
              <For each={props.dir.members()}>
                {(m) => <option value={m.account_id}>{shown(m)}</option>}
              </For>
              <For each={props.dir.robots()}>
                {(r) => <option value={`service:${r.name}`}>{r.name} (service account)</option>}
              </For>
            </NativeSelect>
            <Button variant="secondary" disabled={!adding()} onClick={add}>
              Add
            </Button>
          </div>
          <p class="text-xs text-muted-foreground">
            Adding someone gives them everything the group's bindings grant, so it takes every
            permission those bindings give.
          </p>
        </Show>
      </div>
    </Dialog>
  );
}

// ── Service accounts ────────────────────────────────────────────────────────

export function ServiceAccountsPanel() {
  const dir = useDirectory();
  const manage = () => can("access:manage");
  const [creating, setCreating] = createSignal(false);
  const [name, setName] = createSignal("");
  const [open, setOpen] = createSignal<ServiceAccount | null>(null);
  const [deleting, setDeleting] = createSignal<ServiceAccount | null>(null);
  const create = async () => {
    if (
      await act("Could not create it", () =>
        api.post(teamPath("/service-accounts"), { name: name().trim() }),
      )
    ) {
      setCreating(false);
      setName("");
      void dir.refetchRobots();
    }
  };
  const remove = async () => {
    const account = deleting();
    if (!account) return;
    if (
      await act("Could not delete it", () =>
        api.delete(teamPath(`/service-accounts/${account.name}`)),
      )
    ) {
      setDeleting(null);
      toast(`${account.name} deleted: its tokens no longer work`);
      void dir.refetchRobots();
    }
  };
  return (
    <Panel
      title="Service accounts"
      description="Identities for CI and scripts. A service account is a guest of the team: it holds only what its bindings grant, and acts through deploy tokens."
    >
      <div class="mb-4 flex justify-end">
        <Button
          variant="secondary"
          size="sm"
          disabled={!manage()}
          onClick={() => setCreating(true)}
        >
          New service account
        </Button>
      </div>
      <Show
        when={(dir.robots() ?? []).length > 0}
        fallback={<EmptyState title="No service accounts yet" />}
      >
        <Table>
          <THead>
            <tr>
              <Th>Name</Th>
              <Th>Live tokens</Th>
              <Th>Created</Th>
              <Th align="right">
                <span class="sr-only">Actions</span>
              </Th>
            </tr>
          </THead>
          <tbody>
            <For each={dir.robots()}>
              {(r) => (
                <Tr>
                  <Td class="font-medium">{r.name}</Td>
                  <Td>{r.tokens}</Td>
                  <Td class="text-muted-foreground">
                    {new Date(r.created_at).toLocaleDateString()}
                  </Td>
                  <Td align="right">
                    <Button size="sm" variant="ghost" onClick={() => setOpen(r)}>
                      Tokens
                    </Button>
                    <Show when={manage()}>
                      <Button size="sm" variant="ghost" onClick={() => setDeleting(r)}>
                        Delete
                      </Button>
                    </Show>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
      <Dialog
        open={creating()}
        onOpenChange={setCreating}
        title="New service account"
        description="Give it rights with a binding, then a deploy token to act with."
        footer={
          <>
            <Button variant="secondary" onClick={() => setCreating(false)}>
              Cancel
            </Button>
            <Button disabled={!/^[a-z][a-z0-9-]{1,40}$/.test(name().trim())} onClick={create}>
              Create
            </Button>
          </>
        }
      >
        <Field label="Name" for="robot-name" hint="Lowercase letters, digits and dashes.">
          <Input
            id="robot-name"
            placeholder="ci"
            value={name()}
            onInput={(e) => setName(e.currentTarget.value)}
          />
        </Field>
      </Dialog>
      <Dialog
        open={deleting() !== null}
        onOpenChange={(o) => !o && setDeleting(null)}
        title={`Delete ${deleting()?.name ?? ""}?`}
        description="Its tokens stop working at once and its bindings are removed."
        footer={
          <>
            <Button variant="secondary" onClick={() => setDeleting(null)}>
              Cancel
            </Button>
            <Button variant="destructive" onClick={remove}>
              Delete
            </Button>
          </>
        }
      >
        <span />
      </Dialog>
      <Show when={open()}>
        {(r) => (
          <Tokens
            account={r()}
            onClose={() => {
              setOpen(null);
              void dir.refetchRobots();
            }}
          />
        )}
      </Show>
    </Panel>
  );
}

function Tokens(props: { account: ServiceAccount; onClose: () => void }) {
  const base = () => teamPath(`/service-accounts/${props.account.name}/tokens`);
  const [tokens, { refetch }] = createResource(() => api.get<Token[]>(base()));
  const manage = () => can("access:manage");
  const [name, setName] = createSignal("");
  const [days, setDays] = createSignal("365");
  const [key, setKey] = createSignal<string | null>(null);
  const issue = async () => {
    try {
      const issued = await api.post<{ key: string }>(base(), {
        name: name().trim(),
        expires_in_days: Number(days()),
      });
      setName("");
      setKey(issued.key);
      void refetch();
    } catch (error) {
      toast("Could not create the token", { description: message(error), tone: "danger" });
    }
  };
  const op = async (t: Token, what: "pause" | "resume" | "roll" | "revoke") => {
    try {
      if (what === "revoke") await api.delete(`${base()}/${t.id}`);
      else {
        const answer = await api.post<{ key?: string } | undefined>(`${base()}/${t.id}:${what}`);
        if (answer?.key) setKey(answer.key);
      }
      void refetch();
    } catch (error) {
      toast(`Could not ${what} it`, { description: message(error), tone: "danger" });
    }
  };
  return (
    <>
      <Dialog
        open
        onOpenChange={(open) => !open && props.onClose()}
        title={`Deploy tokens of ${props.account.name}`}
        description="Each acts as the service account. Roll one to change its secret: the old one keeps working for an hour."
        footer={
          <Button variant="secondary" onClick={props.onClose}>
            Done
          </Button>
        }
      >
        <div class="space-y-4">
          <Show
            when={(tokens() ?? []).length > 0}
            fallback={<p class="text-sm">No live tokens.</p>}
          >
            <ul class="divide-y divide-border text-sm">
              <For each={tokens()}>
                {(t) => (
                  <li class="flex flex-wrap items-center justify-between gap-2 py-2">
                    <span>
                      <span class="font-medium">{t.name}</span>{" "}
                      <code class="text-xs">oned_{t.prefix}_…</code>
                      <span class="block text-xs text-muted-foreground">
                        {t.paused_at ? "Paused" : "Active"}
                        {t.expires_at
                          ? `, expires ${new Date(t.expires_at).toLocaleDateString()}`
                          : ""}
                      </span>
                    </span>
                    <Show when={manage()}>
                      <span class="flex gap-1">
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() => void op(t, t.paused_at ? "resume" : "pause")}
                        >
                          {t.paused_at ? "Resume" : "Pause"}
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => void op(t, "roll")}>
                          Roll
                        </Button>
                        <Button size="sm" variant="ghost" onClick={() => void op(t, "revoke")}>
                          Revoke
                        </Button>
                      </span>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
          <Show when={manage()}>
            <div class="grid gap-2 sm:grid-cols-[1fr_auto_auto]">
              <Input
                aria-label="New token's name"
                placeholder="deploy"
                value={name()}
                onInput={(e) => setName(e.currentTarget.value)}
              />
              <NativeSelect
                aria-label="Expires"
                value={days()}
                onChange={(e) => setDays(e.currentTarget.value)}
              >
                <option value="30">in 30 days</option>
                <option value="90">in 90 days</option>
                <option value="365">in a year</option>
                <option value="730">in two years</option>
              </NativeSelect>
              <Button variant="secondary" disabled={!name().trim()} onClick={issue}>
                New token
              </Button>
            </div>
          </Show>
        </div>
      </Dialog>
      <Dialog
        open={key() !== null}
        onOpenChange={(o) => !o && setKey(null)}
        title="Copy the token now"
        description="This is the only time it is shown. Store it in your CI's secrets."
        footer={
          <Button
            onClick={() => {
              void navigator.clipboard?.writeText(key() ?? "");
              toast("Copied");
            }}
          >
            Copy
          </Button>
        }
      >
        <code class="block break-all rounded-md bg-surface-secondary p-3 text-xs">{key()}</code>
      </Dialog>
    </>
  );
}
