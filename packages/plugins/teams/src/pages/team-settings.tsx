import {
  A,
  api,
  can,
  me,
  refreshSession,
  useLiveQuery,
  useNavigate,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Avatar,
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
  Spinner,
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
import Users from "lucide-solid/icons/users";
import { createMemo, createResource, createSignal, For, type JSX, Show } from "solid-js";
import {
  type AuditEntry,
  act,
  type Invitation,
  type Member,
  type Role,
  type Roles,
  type Team,
  teamPath,
} from "../shared";
import { AccessPanel, GroupsPanel, ServiceAccountsPanel } from "./access";

// ── /settings/team ──────────────────────────────────────────────────────────

export default function TeamSettings() {
  const [params, setParams] = useSearchParams();
  const tab = () => (typeof params.tab === "string" ? params.tab : "general");
  const workspaceId = () => me()?.workspace.id ?? "";
  const topics = () => (workspaceId() ? [`team:${workspaceId()}`] : []);
  const [team, { refetch }] = useLiveQuery(() => api.get<Team>(teamPath()), topics);

  const tabs = createMemo(() => {
    const list = [
      { value: "general", label: "General" },
      { value: "members", label: "Members" },
    ];
    // Pending invitations name the invitees' addresses: only for those who may invite.
    if (!team()?.personal && can("teams:invite")) {
      list.push({ value: "invitations", label: "Invitations" });
    }
    list.push({ value: "roles", label: "Roles" });
    // Bindings, groups and service accounts name other people: `access:read` (decision 29).
    if (!team()?.personal && can("access:read")) {
      list.push(
        { value: "access", label: "Access" },
        { value: "groups", label: "Groups" },
        { value: "service-accounts", label: "Service accounts" },
      );
    }
    list.push({ value: "security", label: "Security" });
    if (can("audit:read")) list.push({ value: "audit", label: "Audit log" });
    return list;
  });

  return (
    <>
      <PageHeader
        title={team()?.name ?? "Team"}
        description={
          team()?.personal
            ? "Your personal workspace. Create a team to collaborate."
            : "Members, invitations, roles and security for this team."
        }
        icon={<Users class="h-4 w-4" />}
        actions={
          <Show when={team()}>
            <Badge tone={team()?.personal ? "neutral" : "primary"}>
              {team()?.personal ? "Personal" : `${team()?.members} members`}
            </Badge>
          </Show>
        }
      />
      <Show when={team()} fallback={<Spinner />}>
        {(t) => (
          <Tabs value={tab()} onChange={(value) => setParams({ tab: value })} tabs={tabs()}>
            <div class="mt-6">
              <TabPanel value="general">
                <General team={t()} onChange={refetch} />
              </TabPanel>
              <TabPanel value="members">
                <Members team={t()} topics={topics} />
              </TabPanel>
              <TabPanel value="invitations">
                <Invitations topics={topics} />
              </TabPanel>
              <TabPanel value="roles">
                <RolesPanel topics={topics} />
              </TabPanel>
              <TabPanel value="access">
                <AccessPanel topics={topics} />
              </TabPanel>
              <TabPanel value="groups">
                <GroupsPanel />
              </TabPanel>
              <TabPanel value="service-accounts">
                <ServiceAccountsPanel />
              </TabPanel>
              <TabPanel value="security">
                <Security team={t()} />
                <SecondFactorRule team={t()} onChange={refetch} />
              </TabPanel>
              <TabPanel value="audit">
                <Audit topics={topics} />
              </TabPanel>
            </div>
          </Tabs>
        )}
      </Show>
    </>
  );
}

function Section(props: { title: string; description?: string; children: JSX.Element }) {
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

function General(props: { team: Team; onChange: () => void }) {
  const navigate = useNavigate();
  const [name, setName] = createSignal(props.team.name);
  const [confirmDelete, setConfirmDelete] = createSignal(false);
  const [confirmText, setConfirmText] = createSignal("");

  const rename = async (event: SubmitEvent) => {
    event.preventDefault();
    if (await act("Could not rename", () => api.patch(teamPath(), { name: name().trim() }))) {
      toast("Team renamed", { tone: "success" });
      await refreshSession();
      props.onChange();
    }
  };

  const remove = async () => {
    if (await act("Could not delete the team", () => api.delete(teamPath()))) {
      setConfirmDelete(false);
      await refreshSession();
      toast("Team deleted");
      navigate("/");
    }
  };

  return (
    <>
      <Section title="Team name" description="Shown in the team switcher and on invitations.">
        <form class="flex max-w-md gap-3" onSubmit={rename}>
          <Input
            aria-label="Team name"
            maxLength={64}
            value={name()}
            disabled={!can("teams:manage")}
            onInput={(e) => setName(e.currentTarget.value)}
          />
          <Button type="submit" variant="secondary" disabled={!can("teams:manage")}>
            Save
          </Button>
        </form>
      </Section>
      <Show when={!props.team.personal && can("teams:delete")}>
        <Section
          title="Delete team"
          description="Removes the team for every member. Projects must be deleted or transferred first."
        >
          <Button variant="destructive" onClick={() => setConfirmDelete(true)}>
            Delete team
          </Button>
        </Section>
        <Dialog
          open={confirmDelete()}
          onOpenChange={setConfirmDelete}
          title={`Delete ${props.team.name}?`}
          description="This cannot be undone. Type the team name to confirm."
          footer={
            <>
              <Button variant="secondary" onClick={() => setConfirmDelete(false)}>
                Cancel
              </Button>
              <Button
                variant="destructive"
                disabled={confirmText() !== props.team.name}
                onClick={remove}
              >
                Delete
              </Button>
            </>
          }
        >
          <Input
            aria-label="Team name to confirm"
            value={confirmText()}
            onInput={(e) => setConfirmText(e.currentTarget.value)}
          />
        </Dialog>
      </Show>
    </>
  );
}

function Members(props: { team: Team; topics: () => string[] }) {
  const [members] = useLiveQuery(() => api.get<Member[]>(teamPath("/members")), props.topics);
  const [roles] = createResource(() => api.get<Roles>(teamPath("/roles")));
  const [transferTo, setTransferTo] = createSignal<Member | null>(null);
  const self = () => me()?.account.id;
  const assignable = () => (roles()?.roles ?? []).filter((r) => r.name !== "owner");

  const changeRole = (member: Member, role: string) =>
    act("Could not change the role", () =>
      api.put(teamPath(`/members/${member.account_id}`), { role }),
    ).then((ok) => ok && toast(`${member.name || member.email} is now ${role}`));

  const remove = async (member: Member) => {
    const leaving = member.account_id === self();
    if (
      await act(leaving ? "Could not leave" : "Could not remove", () =>
        api.delete(teamPath(`/members/${member.account_id}`)),
      )
    ) {
      if (leaving) {
        await refreshSession();
        window.location.assign("/");
      }
    }
  };

  const transfer = async () => {
    const target = transferTo();
    if (!target) return;
    if (
      await act("Could not transfer ownership", () =>
        api.post(teamPath("/transfer"), { account_id: target.account_id }),
      )
    ) {
      setTransferTo(null);
      await refreshSession();
      toast(`${target.name || target.email} now owns the team`, { tone: "success" });
    }
  };

  return (
    <>
      <Table>
        <THead>
          <tr>
            <Th>Member</Th>
            <Th>Role</Th>
            <Th>Joined</Th>
            <Th align="right">
              <span class="sr-only">Actions</span>
            </Th>
          </tr>
        </THead>
        <tbody>
          <For each={members()}>
            {(m) => (
              <Tr>
                <Td>
                  <div class="flex items-center gap-3">
                    <Avatar name={m.name || m.email} src={m.avatar_url} size={28} />
                    <div class="min-w-0">
                      <p class="truncate font-medium">
                        {m.name || m.email}
                        <Show when={m.account_id === self()}>
                          <span class="ml-2 text-xs text-muted-foreground">(you)</span>
                        </Show>
                      </p>
                      <p class="truncate text-xs text-muted-foreground">{m.email}</p>
                    </div>
                  </div>
                </Td>
                <Td>
                  <Show
                    when={can("teams:manage") && m.role !== "owner" && !props.team.personal}
                    fallback={
                      <Badge tone={m.role === "owner" ? "primary" : "neutral"}>{m.role}</Badge>
                    }
                  >
                    <NativeSelect
                      aria-label={`Role of ${m.email}`}
                      value={m.role}
                      onChange={(e) => void changeRole(m, e.currentTarget.value)}
                    >
                      <For each={assignable()}>
                        {(r) => <option value={r.name}>{r.label ?? r.name}</option>}
                      </For>
                    </NativeSelect>
                  </Show>
                </Td>
                <Td class="text-muted-foreground">{new Date(m.joined_at).toLocaleDateString()}</Td>
                <Td align="right">
                  <Show when={!props.team.personal}>
                    <div class="flex justify-end gap-2">
                      <Show when={can("teams:transfer") && m.role !== "owner"}>
                        <Button size="sm" variant="ghost" onClick={() => setTransferTo(m)}>
                          Make owner
                        </Button>
                      </Show>
                      <Show
                        when={
                          m.role !== "owner" && (m.account_id === self() || can("teams:manage"))
                        }
                      >
                        <Button size="sm" variant="ghost" onClick={() => void remove(m)}>
                          {m.account_id === self() ? "Leave" : "Remove"}
                        </Button>
                      </Show>
                    </div>
                  </Show>
                </Td>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
      <Dialog
        open={transferTo() !== null}
        onOpenChange={(open) => !open && setTransferTo(null)}
        title="Transfer ownership?"
        description={`${transferTo()?.name || transferTo()?.email} becomes the owner; you become an admin.`}
        footer={
          <>
            <Button variant="secondary" onClick={() => setTransferTo(null)}>
              Cancel
            </Button>
            <Button onClick={transfer}>Transfer</Button>
          </>
        }
      />
    </>
  );
}

function Invitations(props: { topics: () => string[] }) {
  const [pending] = useLiveQuery(
    () => api.get<Invitation[]>(teamPath("/invitations")),
    props.topics,
  );
  const [roles] = createResource(() => api.get<Roles>(teamPath("/roles")));
  const [email, setEmail] = createSignal("");
  const [role, setRole] = createSignal("member");
  const [busy, setBusy] = createSignal(false);

  const invite = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    const ok = await act("Could not invite", () =>
      api.post(teamPath("/invitations"), { email: email().trim(), role: role() }),
    );
    setBusy(false);
    if (ok) {
      toast(`Invitation sent to ${email().trim()}`, { tone: "success" });
      setEmail("");
    }
  };

  return (
    <>
      <Show when={can("teams:invite")}>
        <Section title="Invite someone" description="They get an email link that works for 7 days.">
          <form class="flex flex-wrap gap-3" onSubmit={invite}>
            <Input
              class="min-w-64 flex-1"
              type="email"
              required
              aria-label="Email"
              placeholder="teammate@company.com"
              value={email()}
              onInput={(e) => setEmail(e.currentTarget.value)}
            />
            <NativeSelect
              aria-label="Role"
              class="w-40"
              value={role()}
              onChange={(e) => setRole(e.currentTarget.value)}
            >
              <For each={(roles()?.roles ?? []).filter((r) => r.name !== "owner")}>
                {(r) => <option value={r.name}>{r.label ?? r.name}</option>}
              </For>
            </NativeSelect>
            <Button type="submit" loading={busy()}>
              Send invitation
            </Button>
          </form>
        </Section>
      </Show>
      <Show
        when={(pending() ?? []).length > 0}
        fallback={<EmptyState title="No pending invitations" />}
      >
        <Table>
          <THead>
            <tr>
              <Th>Email</Th>
              <Th>Role</Th>
              <Th>Sent</Th>
              <Th align="right">
                <span class="sr-only">Actions</span>
              </Th>
            </tr>
          </THead>
          <tbody>
            <For each={pending()}>
              {(i) => (
                <Tr>
                  <Td>{i.email}</Td>
                  <Td>
                    <Badge>{i.role}</Badge>
                  </Td>
                  <Td class="text-muted-foreground">
                    {new Date(i.created_at).toLocaleDateString()}
                  </Td>
                  <Td align="right">
                    <Show when={can("teams:invite")}>
                      <div class="flex justify-end gap-2">
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() =>
                            void act("Could not resend", () =>
                              api.post(teamPath(`/invitations/${i.id}/resend`)),
                            ).then((ok) => ok && toast("Invitation re-sent"))
                          }
                        >
                          Resend
                        </Button>
                        <Button
                          size="sm"
                          variant="ghost"
                          onClick={() =>
                            void act("Could not revoke", () =>
                              api.delete(teamPath(`/invitations/${i.id}`)),
                            )
                          }
                        >
                          Revoke
                        </Button>
                      </div>
                    </Show>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
    </>
  );
}

function RolesPanel(props: { topics: () => string[] }) {
  const [data] = useLiveQuery(() => api.get<Roles>(teamPath("/roles")), props.topics);
  const [editing, setEditing] = createSignal<Role | null>(null);
  const [name, setName] = createSignal("");
  const [label, setLabel] = createSignal("");
  const [granted, setGranted] = createSignal<Set<string>>(new Set());

  const open = (role: Role | null) => {
    setEditing(role ?? { name: "", label: null, base: false, permissions: [] });
    setName(role?.name ?? "");
    setLabel(role?.label ?? "");
    setGranted(new Set(role?.permissions ?? []));
  };
  const toggle = (token: string) => {
    const next = new Set(granted());
    if (next.has(token)) next.delete(token);
    else next.add(token);
    setGranted(next);
  };
  const save = async () => {
    const ok = await act("Could not save the role", () =>
      api.put(teamPath(`/roles/${encodeURIComponent(name().trim())}`), {
        label: label().trim() || null,
        permissions: [...granted()],
      }),
    );
    if (ok) setEditing(null);
  };
  const grouped = createMemo(() => {
    const groups = new Map<string, string[]>();
    for (const token of data()?.catalog ?? []) {
      const [plugin = token] = token.split(":");
      groups.set(plugin, [...(groups.get(plugin) ?? []), token]);
    }
    return [...groups.entries()];
  });

  return (
    <>
      <div class="mb-4 flex justify-end">
        <Show when={can("teams:manage")}>
          <Button variant="secondary" onClick={() => open(null)}>
            New custom role
          </Button>
        </Show>
      </div>
      <Table>
        <THead>
          <tr>
            <Th>Role</Th>
            <Th>Permissions</Th>
            <Th align="right">
              <span class="sr-only">Actions</span>
            </Th>
          </tr>
        </THead>
        <tbody>
          <For each={data()?.roles}>
            {(r) => (
              <Tr>
                <Td>
                  <span class="font-medium">{r.label ?? r.name}</span>
                  <Show when={r.base}>
                    <Badge class="ml-2">built-in</Badge>
                  </Show>
                </Td>
                <Td class="text-xs text-muted-foreground">{r.permissions.length} permissions</Td>
                <Td align="right">
                  <Show when={!r.base && can("teams:manage")}>
                    <div class="flex justify-end gap-2">
                      <Button size="sm" variant="ghost" onClick={() => open(r)}>
                        Edit
                      </Button>
                      <Button
                        size="sm"
                        variant="ghost"
                        onClick={() =>
                          void act("Could not delete the role", () =>
                            api.delete(teamPath(`/roles/${encodeURIComponent(r.name)}`)),
                          )
                        }
                      >
                        Delete
                      </Button>
                    </div>
                  </Show>
                </Td>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
      <Dialog
        open={editing() !== null}
        onOpenChange={(o) => !o && setEditing(null)}
        title={editing()?.name ? `Edit ${editing()?.name}` : "New custom role"}
        description="A custom role holds exactly the permissions you tick."
        class="max-w-2xl"
        footer={
          <>
            <Button variant="secondary" onClick={() => setEditing(null)}>
              Cancel
            </Button>
            <Button onClick={save} disabled={!name().trim()}>
              Save role
            </Button>
          </>
        }
      >
        <div class="grid gap-4 sm:grid-cols-2">
          <Field label="Name" for="role-name" hint="lower-case, e.g. billing-viewer">
            <Input
              id="role-name"
              value={name()}
              disabled={Boolean(editing()?.name)}
              onInput={(e) => setName(e.currentTarget.value.toLowerCase())}
            />
          </Field>
          <Field label="Label" for="role-label">
            <Input
              id="role-label"
              value={label()}
              onInput={(e) => setLabel(e.currentTarget.value)}
            />
          </Field>
        </div>
        <div class="mt-4 max-h-80 space-y-4 overflow-y-auto">
          <For each={grouped()}>
            {([plugin, tokens]) => (
              <fieldset>
                <legend class="mb-2 text-xs font-semibold uppercase text-muted-foreground">
                  {plugin}
                </legend>
                <div class="grid gap-1 sm:grid-cols-2">
                  <For each={tokens}>
                    {(token) => (
                      <label class="flex items-center gap-2 text-sm">
                        <input
                          type="checkbox"
                          checked={granted().has(token)}
                          onChange={() => toggle(token)}
                        />
                        <code class="text-xs">{token}</code>
                      </label>
                    )}
                  </For>
                </div>
              </fieldset>
            )}
          </For>
        </div>
      </Dialog>
    </>
  );
}

function Security(props: { team: Team }) {
  const [providers] = createResource(() =>
    api.get<{ providers: { id: string; label: string }[] }>("/v1/auth/providers"),
  );
  const [provider, setProvider] = createSignal(props.team.sso_provider ?? "");
  // A team's own identity provider (`sso:<config>`) is set on the single sign-on page; here
  // only installation-wide providers are chosen (spec 011 D8).
  const ownIdp = () => props.team.sso_provider?.startsWith("sso:") ?? false;
  const save = async () => {
    const ok = await act("Could not change the requirement", () =>
      api.put(teamPath("/sso"), { provider: provider() || null }),
    );
    if (ok) {
      toast(
        provider() ? `Members must now sign in with ${provider()}` : "Any sign-in method works",
      );
      await refreshSession();
    }
  };
  return (
    <Section
      title="Required sign-in method"
      description="Members can only act in this team from a session signed in with this provider. Set it from a session signed in that way, so you cannot lock yourself out."
    >
      <Show when={ownIdp()}>
        <Alert class="mb-4" title="This team requires its own identity provider">
          <p class="mt-1">
            It is managed on the{" "}
            <A href="/settings/sso" class="font-medium text-primary hover:underline">
              Single sign-on
            </A>{" "}
            page, where it can be turned off.
          </p>
        </Alert>
      </Show>
      <Show
        when={ownIdp() || (providers()?.providers.length ?? 0) > 0}
        fallback={
          <Alert>
            No identity providers are configured on this installation, so any sign-in method is
            accepted.
          </Alert>
        }
      >
        <div class="flex max-w-md gap-3">
          <NativeSelect
            aria-label="Required provider"
            value={provider()}
            disabled={ownIdp() || !can("teams:manage")}
            onChange={(e) => setProvider(e.currentTarget.value)}
          >
            <option value="">Any method</option>
            <Show when={ownIdp()}>
              <option value={props.team.sso_provider ?? ""}>Team identity provider (SSO)</option>
            </Show>
            <For each={providers()?.providers}>
              {(p) => <option value={p.id}>{p.label}</option>}
            </For>
          </NativeSelect>
          <Button variant="secondary" disabled={ownIdp() || !can("teams:manage")} onClick={save}>
            Save
          </Button>
        </div>
      </Show>
    </Section>
  );
}

/** An owner requires a second factor of the team's members (spec 044 decision 26a). */
function SecondFactorRule(props: { team: Team; onChange: () => void }) {
  const required = () => props.team.require_second_factor === true;
  const owner = () => props.team.role === "owner";
  const [busy, setBusy] = createSignal(false);
  const toggle = async () => {
    setBusy(true);
    const next = !required();
    const ok = await act("Could not change the requirement", () =>
      api.put(teamPath("/second-factor"), { required: next }),
    );
    setBusy(false);
    if (ok) {
      toast(next ? "Members must now hold a second factor" : "A second factor is optional again");
      props.onChange();
    }
  };
  return (
    <Section
      title="Second factor"
      description="When required, a member without a passkey or an authenticator app can only add one: everything else of the team's answers that they need it first. Service accounts are exempt."
    >
      <div class="flex flex-wrap items-center gap-3">
        <StatusChip
          tone={required() ? "info" : "neutral"}
          label={required() ? "Required" : "Optional"}
        />
        <Show
          when={owner()}
          fallback={<span class="text-sm text-muted-foreground">Only an owner changes this.</span>}
        >
          <Button variant="secondary" disabled={busy()} onClick={toggle}>
            {required() ? "Stop requiring it" : "Require a second factor"}
          </Button>
          <Show when={!required()}>
            <span class="text-sm text-muted-foreground">
              Add one to your own account first:{" "}
              <A
                href="/settings/account?tab=security"
                class="font-medium text-primary hover:underline"
              >
                Account → Security
              </A>
              .
            </span>
          </Show>
        </Show>
      </div>
    </Section>
  );
}

function actorLabel(actor: AuditEntry["actor"]): string {
  if (typeof actor === "string") return actor;
  return actor.account ?? actor.kind ?? "system";
}

function Audit(props: { topics: () => string[] }) {
  const [entries] = useLiveQuery(
    () => api.get<AuditEntry[]>(teamPath("/audit?limit=100")),
    props.topics,
  );
  return (
    <Show when={(entries() ?? []).length > 0} fallback={<EmptyState title="Nothing yet" />}>
      <Table>
        <THead>
          <tr>
            <Th>When</Th>
            <Th>Action</Th>
            <Th>Target</Th>
            <Th>By</Th>
          </tr>
        </THead>
        <tbody>
          <For each={entries()}>
            {(e) => (
              <Tr>
                <Td class="tabular-nums text-muted-foreground">
                  {new Date(e.at).toLocaleString()}
                </Td>
                <Td>
                  <code class="text-xs">{e.action}</code>
                </Td>
                <Td class="text-xs text-muted-foreground">{e.target ?? "—"}</Td>
                <Td class="text-xs text-muted-foreground">{actorLabel(e.actor)}</Td>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
    </Show>
  );
}
