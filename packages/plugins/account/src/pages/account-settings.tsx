import { ApiProblem, api, can, me, refreshSession, useSearchParams } from "@ever-one/plugin-sdk";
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
  Table,
  TabPanel,
  Tabs,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import UserRound from "lucide-solid/icons/user-round";
import { createResource, createSignal, For, type JSX, Show } from "solid-js";
import { SecondFactors } from "./second-factors";

interface Session {
  id: string;
  /** How it signed in: `email`, a provider id, or a team's own IdP (`sso:<config>`). */
  method?: string;
  /** The one team a session from a team's IdP reaches. */
  scope_workspace_id?: string | null;
  user_agent: string | null;
  ip: string | null;
  created_at: string;
  last_seen_at: string;
  current: boolean;
}

interface Identity {
  id: string;
  provider: string;
  label: string | null;
  created_at: string;
}

interface ApiKey {
  id: string;
  name: string;
  prefix: string;
  workspace_id: string;
  scopes: string[];
  created_at: string;
  last_used_at: string | null;
  expires_at: string | null;
}

interface Issued {
  id: string;
  key: string;
  prefix: string;
}

/** `GET /v1/sso-oidc/mine`: a team's identity provider that can sign this account in. */
interface SsoLink {
  config_id: string;
  workspace_id: string;
  team_name: string;
  label: string;
  linked_at: string;
}

interface Provider {
  id: string;
  label: string;
}

/** The account's SSO connections; `null` when this server has no single sign-on (404). */
async function loadSsoLinks(): Promise<SsoLink[] | null> {
  try {
    return await api.get<SsoLink[]>("/v1/sso-oidc/mine");
  } catch (error) {
    if (error instanceof ApiProblem && error.status === 404) return null;
    throw error;
  }
}

/**
 * How a session signed in, and what it reaches: "Email link", "GitHub", or "Acme SSO, Acme only"
 * for a session a team's identity provider created (spec 011 D15).
 */
export function describeMethod(
  session: Pick<Session, "method" | "scope_workspace_id">,
  known: {
    links?: SsoLink[] | null;
    providers?: Provider[] | null;
    teams?: { id: string; name: string }[];
  },
): string | null {
  const method = session.method;
  if (!method) return null;
  let label: string;
  if (method === "email") label = "Email link";
  else if (method.startsWith("sso:")) {
    const id = method.slice(4);
    label = known.links?.find((l) => l.config_id === id)?.label ?? "Single sign-on";
  } else label = known.providers?.find((p) => p.id === method)?.label ?? method;
  const scope = session.scope_workspace_id;
  if (!scope) return label;
  const team =
    known.links?.find((l) => l.workspace_id === scope)?.team_name ??
    known.teams?.find((t) => t.id === scope)?.name;
  return team ? `${label}, ${team} only` : `${label}, one team only`;
}

function message(error: unknown): string {
  return error instanceof ApiProblem ? error.detail || error.message : String(error);
}

async function act(label: string, run: () => Promise<unknown>): Promise<boolean> {
  try {
    await run();
    return true;
  } catch (error) {
    toast(label, { description: message(error), tone: "danger" });
    return false;
  }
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

/** "Chrome on Windows" from a user agent, without a parser dependency. */
export function describeAgent(ua: string | null): string {
  if (!ua) return "Unknown device";
  const browser = /Edg\//.test(ua)
    ? "Edge"
    : /Firefox\//.test(ua)
      ? "Firefox"
      : /Chrome\//.test(ua)
        ? "Chrome"
        : /Safari\//.test(ua)
          ? "Safari"
          : /curl\//.test(ua)
            ? "curl"
            : "Browser";
  const os = /Windows/.test(ua)
    ? "Windows"
    : /Mac OS X|Macintosh/.test(ua)
      ? "macOS"
      : /Android/.test(ua)
        ? "Android"
        : /iPhone|iPad/.test(ua)
          ? "iOS"
          : /Linux/.test(ua)
            ? "Linux"
            : "";
  return os ? `${browser} on ${os}` : browser;
}

function Profile() {
  const [name, setName] = createSignal(me()?.account.name ?? "");
  const [avatar, setAvatar] = createSignal(me()?.account.avatar_url ?? "");
  const save = async (event: SubmitEvent) => {
    event.preventDefault();
    const ok = await act("Could not save", () =>
      api.patch("/v1/account", { name: name().trim(), avatar_url: avatar().trim() || null }),
    );
    if (ok) {
      await refreshSession();
      toast("Profile saved", { tone: "success" });
    }
  };
  return (
    <Section title="Profile" description="How teammates see you.">
      <form class="max-w-md space-y-4" onSubmit={save}>
        <div class="flex items-center gap-4">
          <Avatar name={name() || me()?.account.email || "?"} src={avatar() || null} size={48} />
          <div class="text-sm text-muted-foreground">{me()?.account.email}</div>
        </div>
        <Field label="Name" for="profile-name">
          <Input
            id="profile-name"
            maxLength={80}
            value={name()}
            onInput={(e) => setName(e.currentTarget.value)}
          />
        </Field>
        <Field
          label="Avatar URL"
          for="profile-avatar"
          hint="An https:// image; leave empty for initials."
        >
          <Input
            id="profile-avatar"
            type="url"
            value={avatar()}
            onInput={(e) => setAvatar(e.currentTarget.value)}
          />
        </Field>
        <Button type="submit">Save</Button>
      </form>
    </Section>
  );
}

function Sessions() {
  const [sessions, { refetch }] = createResource(() => api.get<Session[]>("/v1/account/sessions"));
  // Labels for methods and scopes; a session list without them still works.
  const [links] = createResource(() => loadSsoLinks().catch(() => null));
  const [providers] = createResource(() =>
    api.get<{ providers: Provider[] }>("/v1/auth/providers").catch(() => null),
  );
  const method = (s: Session) =>
    describeMethod(s, {
      links: links(),
      providers: providers()?.providers,
      teams: me()?.workspaces,
    });
  const revoke = async (id: string) => {
    if (
      await act("Could not sign that session out", () => api.delete(`/v1/account/sessions/${id}`))
    )
      refetch();
  };
  const revokeOthers = async () => {
    const ok = await act("Could not sign out other sessions", async () => {
      const result = await api.delete<{ revoked: number }>("/v1/account/sessions/others");
      toast(`Signed out ${result.revoked} other session(s)`);
    });
    if (ok) refetch();
  };
  return (
    <Section
      title="Sessions"
      description="Where you are signed in. Sign out anything you don't recognise."
    >
      <div class="mb-4 flex justify-end">
        <Button variant="secondary" size="sm" onClick={revokeOthers}>
          Sign out everywhere else
        </Button>
      </div>
      <Table>
        <THead>
          <tr>
            <Th>Device</Th>
            <Th>IP</Th>
            <Th>Last active</Th>
            <Th align="right">
              <span class="sr-only">Actions</span>
            </Th>
          </tr>
        </THead>
        <tbody>
          <For each={sessions()}>
            {(s) => (
              <Tr>
                <Td>
                  {describeAgent(s.user_agent)}
                  <Show when={s.current}>
                    <Badge tone="success" class="ml-2">
                      this device
                    </Badge>
                  </Show>
                  <Show when={method(s)}>
                    {(text) => <span class="block text-xs text-muted-foreground">{text()}</span>}
                  </Show>
                </Td>
                <Td class="text-muted-foreground">{s.ip ?? "—"}</Td>
                <Td class="text-muted-foreground">{new Date(s.last_seen_at).toLocaleString()}</Td>
                <Td align="right">
                  <Show when={!s.current}>
                    <Button size="sm" variant="ghost" onClick={() => void revoke(s.id)}>
                      Sign out
                    </Button>
                  </Show>
                </Td>
              </Tr>
            )}
          </For>
        </tbody>
      </Table>
    </Section>
  );
}

function SignInMethods() {
  const [identities, { refetch }] = createResource(() =>
    api.get<Identity[]>("/v1/account/identities"),
  );
  const [providers] = createResource(() =>
    api.get<{ providers: { id: string; label: string }[] }>("/v1/auth/providers"),
  );
  const linked = (id: string) => (identities() ?? []).some((i) => i.provider === id);
  const unlink = async (id: string) => {
    if (await act("Could not unlink", () => api.delete(`/v1/account/identities/${id}`))) refetch();
  };
  return (
    <Section
      title="Sign-in methods"
      description="An email link to your address always works. Link providers to sign in with one click."
    >
      <div class="space-y-2">
        <div class="flex items-center justify-between rounded-md border border-border px-4 py-3">
          <div>
            <p class="text-sm font-medium">Email link</p>
            <p class="text-xs text-muted-foreground">{me()?.account.email}</p>
          </div>
          <Badge tone="success">always on</Badge>
        </div>
        <For each={providers()?.providers}>
          {(p) => (
            <div class="flex items-center justify-between rounded-md border border-border px-4 py-3">
              <div>
                <p class="text-sm font-medium">{p.label}</p>
                <p class="text-xs text-muted-foreground">
                  {(identities() ?? []).find((i) => i.provider === p.id)?.label ?? "Not linked"}
                </p>
              </div>
              <Show
                when={linked(p.id)}
                fallback={
                  // A server route: `rel="external"` keeps the router from opening it in the app.
                  <a
                    class="text-sm font-medium text-primary hover:underline"
                    href={`/v1/auth/oauth/${p.id}/start?link=1&redirect=${encodeURIComponent("/settings/account?tab=sign-in")}`}
                    rel="external"
                  >
                    Connect {p.label}
                  </a>
                }
              >
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => {
                    const identity = (identities() ?? []).find((i) => i.provider === p.id);
                    if (identity) void unlink(identity.id);
                  }}
                >
                  Unlink
                </Button>
              </Show>
            </div>
          )}
        </For>
      </div>
    </Section>
  );
}

/**
 * The teams whose own identity provider can sign this account in (spec 011 I2: an IdP never joins
 * an account by itself, and every connection shows here). Hidden on a server without single
 * sign-on.
 */
function SingleSignOn() {
  const [links, { refetch }] = createResource(loadSsoLinks);
  const [unlinking, setUnlinking] = createSignal<SsoLink | null>(null);
  // One DELETE per confirmation, however often the button is clicked.
  const [busy, setBusy] = createSignal(false);
  const unlink = async (link: SsoLink) => {
    if (busy()) return;
    setBusy(true);
    const ok = await act("Could not unlink", () =>
      api.delete(`/v1/sso-oidc/mine/${encodeURIComponent(link.config_id)}`),
    ).finally(() => setBusy(false));
    if (ok) {
      toast(`${link.label} unlinked`);
      setUnlinking(null);
      refetch();
    }
  };
  return (
    <Show when={links.error || (links() !== undefined && links() !== null)}>
      <Section
        title="Single sign-on"
        description="Teams whose own identity provider can sign you in. A session it starts reaches that team only."
      >
        <Show
          when={!links.error}
          fallback={<Alert tone="danger">Could not load them: {message(links.error)}</Alert>}
        >
          <Show
            when={(links() ?? []).length > 0}
            fallback={
              <p class="text-sm text-muted-foreground">
                No team's identity provider is connected to your account.
              </p>
            }
          >
            <div class="space-y-2">
              <For each={links()}>
                {(link) => (
                  <div class="flex items-center justify-between gap-4 rounded-md border border-border px-4 py-3">
                    <div class="min-w-0">
                      <p class="truncate text-sm font-medium">{link.label}</p>
                      <p class="truncate text-xs text-muted-foreground">
                        {link.team_name} · connected {new Date(link.linked_at).toLocaleDateString()}
                      </p>
                    </div>
                    <Button size="sm" variant="ghost" onClick={() => setUnlinking(link)}>
                      Unlink
                    </Button>
                  </div>
                )}
              </For>
            </div>
          </Show>
        </Show>
        <Dialog
          open={unlinking() !== null}
          onOpenChange={(o) => !o && !busy() && setUnlinking(null)}
          title={`Unlink ${unlinking()?.label ?? "it"}?`}
          description={`It can no longer sign you in, and its sessions and keys end now. While ${unlinking()?.team_name ?? "the team"} requires it, you can't enter that team until you connect again.`}
          footer={
            <>
              <Button variant="secondary" disabled={busy()} onClick={() => setUnlinking(null)}>
                Cancel
              </Button>
              <Button
                variant="destructive"
                loading={busy()}
                onClick={() => {
                  const link = unlinking();
                  if (link) void unlink(link);
                }}
              >
                Unlink
              </Button>
            </>
          }
        />
      </Section>
    </Show>
  );
}

function ApiKeys() {
  const [keys, { refetch }] = createResource(() => api.get<ApiKey[]>("/v1/account/api-keys"));
  const [grantable] = createResource(() =>
    can("keys:create")
      ? api.get<{ grantable: string[] }>("/v1/account/api-keys/scopes")
      : Promise.resolve({ grantable: [] as string[] }),
  );
  const [creating, setCreating] = createSignal(false);
  const [name, setName] = createSignal("");
  const [expires, setExpires] = createSignal("90");
  const [scopes, setScopes] = createSignal<Set<string>>(new Set());
  const [issued, setIssued] = createSignal<Issued | null>(null);

  const create = async () => {
    try {
      const key = await api.post<Issued>("/v1/account/api-keys", {
        name: name().trim(),
        scopes: [...scopes()],
        expires_in_days: expires() === "never" ? null : Number(expires()),
      });
      setCreating(false);
      setIssued(key);
      setName("");
      setScopes(new Set<string>());
      refetch();
    } catch (error) {
      toast("Could not create the key", { description: message(error), tone: "danger" });
    }
  };
  const toggleScope = (token: string) => {
    const next = new Set(scopes());
    if (next.has(token)) next.delete(token);
    else next.add(token);
    setScopes(next);
  };

  return (
    <Section
      title="API keys"
      description="For the `0` CLI, CI and scripts. A key acts as you, in the team that is active when you create it, and never holds more than your role."
    >
      <div class="mb-4 flex justify-end">
        <Button
          variant="secondary"
          size="sm"
          disabled={!can("keys:create")}
          onClick={() => setCreating(true)}
        >
          New API key
        </Button>
      </div>
      <Show when={(keys() ?? []).length > 0} fallback={<EmptyState title="No API keys" />}>
        <Table>
          <THead>
            <tr>
              <Th>Name</Th>
              <Th>Key</Th>
              <Th>Scopes</Th>
              <Th>Last used</Th>
              <Th align="right">
                <span class="sr-only">Actions</span>
              </Th>
            </tr>
          </THead>
          <tbody>
            <For each={keys()}>
              {(k) => (
                <Tr>
                  <Td class="font-medium">{k.name}</Td>
                  <Td>
                    <code class="text-xs">one_{k.prefix}_…</code>
                  </Td>
                  <Td class="text-xs text-muted-foreground">
                    {k.scopes.length ? k.scopes.join(", ") : "everything you can do"}
                  </Td>
                  <Td class="text-muted-foreground">
                    {k.last_used_at ? new Date(k.last_used_at).toLocaleDateString() : "never"}
                  </Td>
                  <Td align="right">
                    <Button
                      size="sm"
                      variant="ghost"
                      onClick={() =>
                        void act("Could not revoke", () =>
                          api.delete(`/v1/account/api-keys/${k.id}`),
                        ).then((ok) => ok && refetch())
                      }
                    >
                      Revoke
                    </Button>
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
        title="New API key"
        description={`Acts in ${me()?.workspace.name ?? "the active team"}.`}
        footer={
          <>
            <Button variant="secondary" onClick={() => setCreating(false)}>
              Cancel
            </Button>
            <Button disabled={!name().trim()} onClick={create}>
              Create key
            </Button>
          </>
        }
      >
        <div class="space-y-4">
          <Field label="Name" for="key-name">
            <Input
              id="key-name"
              maxLength={64}
              placeholder="ci"
              value={name()}
              onInput={(e) => setName(e.currentTarget.value)}
            />
          </Field>
          <Field label="Expires" for="key-expires">
            <NativeSelect
              id="key-expires"
              value={expires()}
              onChange={(e) => setExpires(e.currentTarget.value)}
            >
              <option value="30">in 30 days</option>
              <option value="90">in 90 days</option>
              <option value="365">in a year</option>
              <option value="never">never</option>
            </NativeSelect>
          </Field>
          <div>
            <p class="mb-2 text-xs font-medium">Limit to (optional)</p>
            <div class="grid max-h-48 gap-1 overflow-y-auto sm:grid-cols-2">
              <For each={grantable()?.grantable}>
                {(token) => (
                  <label class="flex items-center gap-2 text-sm">
                    <input
                      type="checkbox"
                      checked={scopes().has(token)}
                      onChange={() => toggleScope(token)}
                    />
                    <code class="text-xs">{token}</code>
                  </label>
                )}
              </For>
            </div>
          </div>
        </div>
      </Dialog>
      <Dialog
        open={issued() !== null}
        onOpenChange={(o) => !o && setIssued(null)}
        title="Copy your key now"
        description="This is the only time it is shown."
        footer={
          <Button
            onClick={() => {
              void navigator.clipboard?.writeText(issued()?.key ?? "");
              toast("Copied");
            }}
          >
            Copy
          </Button>
        }
      >
        <code class="block break-all rounded-md bg-surface-secondary p-3 text-xs">
          {issued()?.key}
        </code>
      </Dialog>
    </Section>
  );
}

function DangerZone() {
  const [open, setOpen] = createSignal(false);
  const [confirm, setConfirm] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const remove = async () => {
    setError(null);
    try {
      await api.delete("/v1/account");
      window.location.assign("/sign-in");
    } catch (e) {
      setError(message(e));
    }
  };
  return (
    <Section
      title="Delete account"
      description="Deletes your account and personal workspace. Teams you own alone must be transferred or deleted first."
    >
      <Button variant="destructive" onClick={() => setOpen(true)}>
        Delete my account
      </Button>
      <Dialog
        open={open()}
        onOpenChange={setOpen}
        title="Delete your account?"
        description={`Type ${me()?.account.email} to confirm. This cannot be undone.`}
        footer={
          <>
            <Button variant="secondary" onClick={() => setOpen(false)}>
              Cancel
            </Button>
            <Button
              variant="destructive"
              disabled={confirm() !== me()?.account.email}
              onClick={remove}
            >
              Delete account
            </Button>
          </>
        }
      >
        <div class="space-y-3">
          <Show when={error()}>
            <Alert tone="danger">{error()}</Alert>
          </Show>
          <Input
            aria-label="Email to confirm"
            value={confirm()}
            onInput={(e) => setConfirm(e.currentTarget.value)}
          />
        </div>
      </Dialog>
    </Section>
  );
}

export default function AccountSettings() {
  const [params, setParams] = useSearchParams();
  const tab = () => (typeof params.tab === "string" ? params.tab : "profile");
  return (
    <>
      <PageHeader
        title="Account"
        description="Your profile, sessions, sign-in methods, second factors and API keys."
        icon={<UserRound class="h-4 w-4" />}
      />
      <Tabs
        value={tab()}
        onChange={(value) => setParams({ tab: value })}
        tabs={[
          { value: "profile", label: "Profile" },
          { value: "sessions", label: "Sessions" },
          { value: "sign-in", label: "Sign-in methods" },
          { value: "security", label: "Security" },
          { value: "api-keys", label: "API keys" },
          { value: "danger", label: "Danger zone" },
        ]}
      >
        <div class="mt-6">
          <TabPanel value="profile">
            <Profile />
          </TabPanel>
          <TabPanel value="sessions">
            <Sessions />
          </TabPanel>
          <TabPanel value="sign-in">
            <SignInMethods />
            <SingleSignOn />
          </TabPanel>
          <TabPanel value="security">
            <SecondFactors />
          </TabPanel>
          <TabPanel value="api-keys">
            <ApiKeys />
          </TabPanel>
          <TabPanel value="danger">
            <DangerZone />
          </TabPanel>
        </div>
      </Tabs>
    </>
  );
}
