import { api, can, me, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  ConfirmByName,
  CopyAsCli,
  Copyable,
  Dialog,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  Loaded,
  NativeSelect,
  PageHeader,
  StatusChip,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import GitBranch from "lucide-solid/icons/git-branch";
import Plus from "lucide-solid/icons/plus";
import { createMemo, createSignal, For, Match, onMount, Show, Switch } from "solid-js";
import {
  type AppForm,
  appInput,
  type Connection,
  connectInput,
  connectionState,
  connectionStatus,
  HOSTS,
  type HostApp,
  hostLabel,
  KIND_WORDS,
} from "../model";
import { SourcePicker } from "../picker";

const topics = () => (me() ? [`sources:${me()?.workspace.id}`] : []);

/** Where an OAuth application sends the person back: register it with the application. */
const oauthCallback = () => `${window.location.origin}/v1/sources/oauth/callback`;

/** Sends the person to the host to authorize a connection's OAuth application (decision 10). */
async function authorize(connection: string) {
  const started = await api.post<{ url: string }>(
    `/v1/sources/connections/${encodeURIComponent(connection)}/authorize`,
    {},
  );
  window.location.assign(started.url);
}

/** Posts an App's manifest to the host, as GitHub's manifest flow asks (decision 7). */
function postManifest(form: AppForm) {
  const element = document.createElement("form");
  element.method = "post";
  element.action = form.post_url;
  const field = document.createElement("input");
  field.type = "hidden";
  field.name = "manifest";
  field.value = form.manifest;
  element.append(field);
  document.body.append(element);
  element.submit();
}

/** Link a Git host: which host, how Ever One proves it may read, and the secret for that. */
function ConnectDialog(props: {
  open: boolean;
  apps: HostApp[];
  onClose: (done: boolean) => void;
}) {
  const [host, setHost] = createSignal<string>("github");
  const hostDef = createMemo(() => HOSTS.find((h) => h.id === host()) ?? HOSTS[0]);
  const [kind, setKind] = createSignal<string>("token");
  const [label, setLabel] = createSignal("");
  const [installation, setInstallation] = createSignal("");
  const [token, setToken] = createSignal("");
  const [user, setUser] = createSignal("");
  const [password, setPassword] = createSignal("");
  const [baseUrl, setBaseUrl] = createSignal("");
  const [hostKey, setHostKey] = createSignal("");
  const [clientId, setClientId] = createSignal("");
  const [clientSecret, setClientSecret] = createSignal("");
  const [app, setApp] = createSignal("");
  const [problem, setProblem] = createSignal<string | null>(null);
  const readyApps = () => props.apps.filter((a) => a.status === "ready" && a.host === host());
  const [busy, setBusy] = createSignal(false);

  const pickHost = (id: string) => {
    setHost(id);
    const def = HOSTS.find((h) => h.id === id);
    if (def && !(def.kinds as readonly string[]).includes(kind())) setKind(def.kinds[0]);
    setProblem(null);
  };

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    const built = connectInput({
      host: host(),
      kind: kind(),
      label: label(),
      installation: installation(),
      token: token(),
      user: user(),
      password: password(),
      base_url: baseUrl(),
      host_key: hostKey(),
      client_id: clientId(),
      client_secret: clientSecret(),
      app: app(),
    });
    if (built.problem !== undefined) {
      setProblem(built.problem);
      return;
    }
    setBusy(true);
    setProblem(null);
    try {
      const made = await api.post<Connection>("/v1/sources/connections", built.input);
      setToken("");
      setPassword("");
      setClientSecret("");
      if (made.kind === "oauth_app") {
        // The application is proved once a person authorizes it on the host.
        await authorize(made.id);
        return;
      }
      toast("Connected", {
        tone: "success",
        description:
          made.kind === "ssh_key"
            ? "Add its public key to the server as a read-only deploy key: it is in the list."
            : `${hostLabel(host())} is linked.`,
      });
      props.onClose(true);
    } catch (e) {
      // A refusal (the host did not prove the link, a host this server has not configured)
      // stays in the form, with the server's words.
      setProblem(problemMessage(e));
    }
    setBusy(false);
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => {
        if (!open) props.onClose(false);
      }}
      title="Connect a Git host"
      description="Ever One reads repositories through the connection, and the host must prove it can. Secrets are stored sealed and never shown again."
      class="max-h-[calc(100dvh-2rem)] max-w-xl overflow-y-auto"
    >
      <form class="space-y-4" onSubmit={submit} noValidate>
        <Show when={problem()}>
          <Alert tone="danger" title="Not connected">
            {problem()}
          </Alert>
        </Show>
        <div class="grid gap-4 sm:grid-cols-2">
          <Field label="Host" for="connect-host">
            <NativeSelect
              id="connect-host"
              value={host()}
              onChange={(e) => pickHost(e.currentTarget.value)}
            >
              <For each={HOSTS}>{(h) => <option value={h.id}>{h.label}</option>}</For>
            </NativeSelect>
          </Field>
          <Field label="How it reads" for="connect-kind">
            <NativeSelect
              id="connect-kind"
              value={kind()}
              onChange={(e) => {
                setKind(e.currentTarget.value);
                setProblem(null);
              }}
            >
              <For each={hostDef().kinds}>
                {(k) => <option value={k}>{KIND_WORDS[k] ?? k}</option>}
              </For>
            </NativeSelect>
          </Field>
        </div>
        <Show when={hostDef().selfManaged}>
          <Field
            label={
              kind() === "ssh_key"
                ? "SSH address"
                : host() === "git"
                  ? "Address"
                  : "Address (self-managed only)"
            }
            for="connect-base"
            hint={
              kind() === "ssh_key"
                ? "ssh://git@git.example.com:2222, or git@git.example.com."
                : host() === "git"
                  ? "The server's address, such as https://git.example.com."
                  : "Leave empty for the hosted service; a server of your own is https://git.example.com."
            }
          >
            <Input
              id="connect-base"
              placeholder={
                kind() === "ssh_key" ? "ssh://git@git.example.com" : "https://git.example.com"
              }
              value={baseUrl()}
              onInput={(e) => setBaseUrl(e.currentTarget.value)}
            />
          </Field>
        </Show>
        <Show when={kind() === "ssh_key" || host() === "gitea"}>
          <Field
            label="Host key (optional)"
            for="connect-host-key"
            hint={
              kind() === "ssh_key"
                ? "The server's SHA256:… fingerprint you checked with its administrator; taken on first contact when empty."
                : "The instance's SSH host key as in known_hosts (ssh-ed25519 AAAA…): clones then use read-only deploy keys."
            }
          >
            <Input
              id="connect-host-key"
              autocomplete="off"
              value={hostKey()}
              onInput={(e) => setHostKey(e.currentTarget.value)}
            />
          </Field>
        </Show>
        <Switch>
          <Match when={kind() === "installation"}>
            <Field
              label="Installation id"
              for="connect-installation"
              hint="The number the host shows for the app's installation on your account or organisation."
            >
              <Input
                id="connect-installation"
                value={installation()}
                onInput={(e) => setInstallation(e.currentTarget.value)}
              />
            </Field>
            <Show when={readyApps().length > 0}>
              <Field
                label="App"
                for="connect-app"
                hint="The platform's App, or one your team registered."
              >
                <NativeSelect
                  id="connect-app"
                  value={app()}
                  onChange={(e) => setApp(e.currentTarget.value)}
                >
                  <option value="">The platform's App</option>
                  <For each={readyApps()}>{(a) => <option value={a.id}>{a.name}</option>}</For>
                </NativeSelect>
              </Field>
            </Show>
          </Match>
          <Match when={kind() === "ssh_key"}>
            <p class="text-sm text-muted-foreground">
              Ever One makes a key for this connection and shows its public half: add it to the
              repository (or the server) as a read-only deploy key.
            </p>
          </Match>
          <Match when={kind() === "oauth_app"}>
            <div class="grid gap-4 sm:grid-cols-2">
              <Field label="Client id" for="connect-client-id">
                <Input
                  id="connect-client-id"
                  autocomplete="off"
                  value={clientId()}
                  onInput={(e) => setClientId(e.currentTarget.value)}
                />
              </Field>
              <Field label="Client secret" for="connect-client-secret">
                <Input
                  id="connect-client-secret"
                  type="password"
                  autocomplete="off"
                  value={clientSecret()}
                  onInput={(e) => setClientSecret(e.currentTarget.value)}
                />
              </Field>
            </div>
            <p class="text-sm text-muted-foreground">
              Register this address as the application's redirect URI, then connect: you are sent to
              the instance to authorize it.
            </p>
            <Copyable value={oauthCallback()} label="redirect URI" />
          </Match>
          <Match when={kind() === "token"}>
            <Field
              label="Access token"
              for="connect-token"
              hint="Read access to the repositories is enough; webhooks need write access to them."
            >
              <Input
                id="connect-token"
                type="password"
                autocomplete="off"
                value={token()}
                onInput={(e) => setToken(e.currentTarget.value)}
              />
            </Field>
          </Match>
          <Match when={kind() === "basic"}>
            <div class="grid gap-4 sm:grid-cols-2">
              <Field label="User" for="connect-user">
                <Input
                  id="connect-user"
                  autocomplete="off"
                  value={user()}
                  onInput={(e) => setUser(e.currentTarget.value)}
                />
              </Field>
              <Field label="Password or app password" for="connect-password">
                <Input
                  id="connect-password"
                  type="password"
                  autocomplete="off"
                  value={password()}
                  onInput={(e) => setPassword(e.currentTarget.value)}
                />
              </Field>
            </div>
          </Match>
          <Match when={kind() === "none"}>
            <p class="text-sm text-muted-foreground">
              No secret: only public repositories can be read, and new commits are found by polling.
            </p>
          </Match>
        </Switch>
        <Field label="Name (optional)" for="connect-label" hint="How the team tells it apart.">
          <Input
            id="connect-label"
            placeholder="acme on GitHub"
            value={label()}
            onInput={(e) => setLabel(e.currentTarget.value)}
          />
        </Field>
        <CopyAsCli
          command={`ever-one sources connect ${host()} --kind ${kind()}${baseUrl().trim() ? ` --base-url ${baseUrl().trim()}` : ""}${app() ? ` --app ${app()}` : ""}${kind() === "token" ? " (the token from ONE_SOURCE_TOKEN)" : ""}${kind() === "oauth_app" ? " --client-id … (the secret from ONE_SOURCE_CLIENT_SECRET)" : ""}`}
        />
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onClose(false)}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            Connect
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/** A server's new SSH host key, accepted once a person checked its fingerprint (decision 12). */
function AcceptHostKeyDialog(props: { connection: Connection; onClose: (done: boolean) => void }) {
  const [fingerprint, setFingerprint] = createSignal("");
  const [problem, setProblem] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    if (!/^SHA256:\S+$/.test(fingerprint().trim())) {
      setProblem("The fingerprint you checked starts with SHA256:.");
      return;
    }
    setBusy(true);
    setProblem(null);
    try {
      await api.post(
        `/v1/sources/connections/${encodeURIComponent(props.connection.id)}/host-key`,
        { fingerprint: fingerprint().trim() },
      );
      toast("Host key accepted", { tone: "success" });
      props.onClose(true);
    } catch (e) {
      setProblem(problemMessage(e));
    }
    setBusy(false);
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) props.onClose(false);
      }}
      title="Accept the server's new host key?"
      description="Every read and poll through this connection is refused until someone accepts the key the server presents now. Check its fingerprint with the server's administrator first."
      class="max-w-xl"
    >
      <form class="space-y-4" onSubmit={submit} noValidate>
        <Show when={problem()}>
          <Alert tone="danger" title="Not accepted">
            {problem()}
          </Alert>
        </Show>
        <Show when={props.connection.host_key_fingerprint}>
          {(pinned) => (
            <p class="text-sm text-muted-foreground">
              Pinned until now: <span class="font-mono">{pinned()}</span>
            </p>
          )}
        </Show>
        <Field label="The fingerprint you checked" for="host-key-fingerprint">
          <Input
            id="host-key-fingerprint"
            placeholder="SHA256:…"
            autocomplete="off"
            value={fingerprint()}
            onInput={(e) => setFingerprint(e.currentTarget.value)}
          />
        </Field>
        <CopyAsCli
          command={`ever-one sources accept-host-key ${props.connection.id} --fingerprint ${fingerprint().trim() || "SHA256:…"}`}
        />
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onClose(false)}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            Accept
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/** Register the team's own GitHub App (decision 7): the form goes to GitHub, which sends you back. */
function RegisterAppDialog(props: { onClose: () => void }) {
  const [name, setName] = createSignal("");
  const [organization, setOrganization] = createSignal("");
  const [webBase, setWebBase] = createSignal("");
  const [problem, setProblem] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    const built = appInput({
      host: "github",
      name: name(),
      organization: organization(),
      web_base: webBase(),
    });
    if (built.problem !== undefined) {
      setProblem(built.problem);
      return;
    }
    setBusy(true);
    setProblem(null);
    try {
      postManifest(await api.post<AppForm>("/v1/sources/apps", built.input));
    } catch (e) {
      setProblem(problemMessage(e));
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) props.onClose();
      }}
      title="Register your own GitHub App"
      description="For an organization that will not install the platform's App, or a GitHub Enterprise Server. You create the App on GitHub; its secrets come back sealed."
      class="max-w-xl"
    >
      <form class="space-y-4" onSubmit={submit} noValidate>
        <Show when={problem()}>
          <Alert tone="danger" title="Not registered">
            {problem()}
          </Alert>
        </Show>
        <Field
          label="Name (optional)"
          for="app-name"
          hint="Unique on GitHub; at most 34 characters."
        >
          <Input id="app-name" value={name()} onInput={(e) => setName(e.currentTarget.value)} />
        </Field>
        <Field
          label="Organization (optional)"
          for="app-organization"
          hint="The organization that will own the App; your own account when empty."
        >
          <Input
            id="app-organization"
            value={organization()}
            onInput={(e) => setOrganization(e.currentTarget.value)}
          />
        </Field>
        <Field
          label="GitHub Enterprise Server (optional)"
          for="app-web-base"
          hint="Its address, such as https://git.example.com; github.com when empty."
        >
          <Input
            id="app-web-base"
            placeholder="https://git.example.com"
            value={webBase()}
            onInput={(e) => setWebBase(e.currentTarget.value)}
          />
        </Field>
        <CopyAsCli command="ever-one sources app-register github" />
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button type="submit" loading={busy()}>
            Continue on GitHub
          </Button>
        </div>
      </form>
    </Dialog>
  );
}

/** The team's own Git host Apps: where to install each, and forgetting one. */
function AppsSection(props: { apps: HostApp[]; manage: boolean; onChange: () => void }) {
  const [registering, setRegistering] = createSignal(false);
  const [removing, setRemoving] = createSignal<HostApp | null>(null);
  const remove = async (a: HostApp) => {
    try {
      await api.delete(`/v1/sources/apps/${encodeURIComponent(a.id)}`);
      toast("App forgotten", { tone: "success", description: "Delete it on GitHub too." });
      props.onChange();
      return true;
    } catch (e) {
      toast("Not forgotten", { tone: "danger", description: problemMessage(e) });
      return false;
    }
  };
  return (
    <section aria-labelledby="apps-title" class="mt-8">
      <div class="mb-4 flex flex-wrap items-end justify-between gap-3">
        <div>
          <h2 id="apps-title" class="text-base font-semibold">
            Your own GitHub Apps
          </h2>
          <p class="text-sm text-muted-foreground">
            For organizations that will not install the platform's App, or a GitHub Enterprise
            Server. Connect an installation of one by choosing it when you connect GitHub.
          </p>
        </div>
        <Show when={props.manage}>
          <Button variant="secondary" onClick={() => setRegistering(true)}>
            <Plus class="h-4 w-4" /> Register an App
          </Button>
        </Show>
      </div>
      <Show
        when={props.apps.length > 0}
        fallback={<p class="text-sm text-muted-foreground">None registered.</p>}
      >
        <Table>
          <caption class="sr-only">Your own GitHub Apps</caption>
          <THead>
            <tr>
              <Th>App</Th>
              <Th>Where</Th>
              <Th>Status</Th>
              <Th>
                <span class="sr-only">Actions</span>
              </Th>
            </tr>
          </THead>
          <tbody>
            <For each={props.apps}>
              {(a) => (
                <Tr>
                  <Td>
                    <p class="font-medium">{a.name}</p>
                    <Copyable value={a.id} label="App id" />
                  </Td>
                  <Td>
                    <p>{a.owner ?? a.organization ?? "your account"}</p>
                    <p class="font-mono text-muted-foreground">{a.web_base}</p>
                  </Td>
                  <Td>
                    <StatusChip
                      tone={a.status === "ready" ? "success" : "warning"}
                      label={a.status === "ready" ? "Ready" : "Not created on GitHub yet"}
                    />
                  </Td>
                  <Td align="right">
                    <div class="flex justify-end gap-2">
                      <Show when={a.install_url}>
                        {(url) => (
                          <a
                            class="text-sm font-medium text-primary underline-offset-4 hover:underline"
                            href={url()}
                            target="_blank"
                            rel="noopener noreferrer"
                          >
                            Install<span class="sr-only"> {a.name}</span>
                          </a>
                        )}
                      </Show>
                      <Show when={props.manage}>
                        <Button size="sm" variant="ghost" onClick={() => setRemoving(a)}>
                          Forget<span class="sr-only"> {a.name}</span>
                        </Button>
                      </Show>
                    </div>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
      <Show when={registering()}>
        <RegisterAppDialog onClose={() => setRegistering(false)} />
      </Show>
      <Show when={removing()}>
        {(a) => (
          <ConfirmByName
            open
            onOpenChange={(open) => {
              if (!open) setRemoving(null);
            }}
            title="Forget this App?"
            name={a().name}
            confirmLabel="Forget"
            cli={`ever-one sources app-remove ${a().id}`}
            onConfirm={() => remove(a())}
          >
            <p>
              Its secrets are erased and its webhooks refused from now on. Connections through it
              must be unlinked first. Delete the App on GitHub too.
            </p>
          </ConfirmByName>
        )}
      </Show>
    </section>
  );
}

/** Browse what a connection can read: a check that it works, before a resource uses it. */
function Browse(props: { connections: Connection[] }) {
  const [picked, setPicked] = createSignal<string | null>(null);
  return (
    <section aria-labelledby="browse-title" class="mt-8">
      <h2 id="browse-title" class="text-base font-semibold">
        Browse a connection
      </h2>
      <p class="mb-4 text-sm text-muted-foreground">
        See what a connection can read. To build a resource from a repository, open the resource and
        choose its source under Source.
      </p>
      <div class="max-w-xl rounded-lg border border-border bg-card p-5">
        <SourcePicker
          connections={props.connections}
          submitLabel="Show the choice"
          onPick={(p) =>
            setPicked(`${p.repo} · branch ${p.branch}${p.root_dir ? ` · ${p.root_dir}` : ""}`)
          }
        />
        <Show when={picked()}>
          {(text) => <p class="mt-3 font-mono text-xs text-muted-foreground">{text()}</p>}
        </Show>
      </div>
    </section>
  );
}

/** Team settings → Git connections (spec 029). */
export default function ConnectionsPage() {
  const [list, { refetch }] = useLiveQuery(
    () => api.get<Connection[]>("/v1/sources/connections"),
    topics,
  );
  const [apps, appsQuery] = useLiveQuery(() => api.get<HostApp[]>("/v1/sources/apps"), topics);
  // The Apps, when they could be read (a team without the GitHub provider has none to show).
  const appList = (): HostApp[] =>
    apps.state === "ready" || apps.state === "refreshing" ? (apps() ?? []) : [];
  const [connecting, setConnecting] = createSignal(false);
  const [removing, setRemoving] = createSignal<Connection | null>(null);
  const [accepting, setAccepting] = createSignal<Connection | null>(null);
  const [returned, setReturned] = createSignal<string | null>(null);
  const manage = () => can("sources:manage");

  // A host sends the person back here after an authorization or an App registration.
  onMount(() => {
    const query = new URLSearchParams(window.location.search);
    const error = query.get("error");
    if (error) setReturned(error);
    else if (query.get("connection")) toast("Authorized", { tone: "success" });
    else if (query.get("app")) {
      toast("App registered", { tone: "success", description: "Install it on your repositories." });
    }
  });

  const startAuthorize = async (c: Connection) => {
    try {
      await authorize(c.id);
    } catch (e) {
      toast("Not started", { tone: "danger", description: problemMessage(e) });
    }
  };

  const disconnect = async (c: Connection) => {
    try {
      await api.delete(`/v1/sources/connections/${encodeURIComponent(c.id)}`);
      toast("Disconnected", { tone: "success" });
      refetch();
      return true;
    } catch (e) {
      toast("Not disconnected", { tone: "danger", description: problemMessage(e) });
      return false;
    }
  };

  return (
    <>
      <PageHeader
        docs="platform/sources"
        title="Git connections"
        description="The Git hosts this team's resources build from: GitHub, GitLab, Gitea or Forgejo, or any Git server. A resource names a connection, a repository and a branch."
        icon={<GitBranch class="h-4 w-4" />}
        local="ever-one sources connections"
        actions={
          <Show when={manage()}>
            <Button onClick={() => setConnecting(true)}>
              <Plus class="h-4 w-4" /> Connect a Git host
            </Button>
          </Show>
        }
      />
      <Show when={returned()}>
        {(why) => (
          <Alert tone="danger" title="The host's answer was not taken" class="mb-4">
            {why()}
          </Alert>
        )}
      </Show>
      <ConnectDialog
        open={connecting()}
        apps={appList()}
        onClose={(done) => {
          setConnecting(false);
          if (done) refetch();
        }}
      />
      <Show when={accepting()}>
        {(c) => (
          <AcceptHostKeyDialog
            connection={c()}
            onClose={(done) => {
              setAccepting(null);
              if (done) refetch();
            }}
          />
        )}
      </Show>
      <Loaded resource={list} subject="Git connections" onRetry={refetch}>
        {(connections) => (
          <Show
            when={connections().length > 0}
            fallback={
              <EmptyState
                icon={<GitBranch class="h-5 w-5" />}
                title="No Git host connected"
                description="Connect one to build resources from its repositories and redeploy on every push. Images from a registry need no connection."
                action={
                  <Show when={manage()}>
                    <Button onClick={() => setConnecting(true)}>Connect a Git host</Button>
                  </Show>
                }
                local="ONE_SOURCE_TOKEN=… ever-one sources connect github --kind token"
                docs={{ page: "platform/sources" }}
              />
            }
          >
            <Table>
              <caption class="sr-only">Git connections</caption>
              <THead>
                <tr>
                  <Th>Connection</Th>
                  <Th>Host</Th>
                  <Th>Reads with</Th>
                  <Th>Status</Th>
                  <Th>Added</Th>
                  <Th>
                    <span class="sr-only">Actions</span>
                  </Th>
                </tr>
              </THead>
              <tbody>
                <For each={connections()}>
                  {(c) => {
                    const status = () => connectionStatus(connectionState(c));
                    return (
                      <Tr>
                        <Td>
                          <p class="font-medium">{c.label || c.login || hostLabel(c.host)}</p>
                          <Copyable value={c.id} label="connection id" />
                        </Td>
                        <Td>
                          {hostLabel(c.host)}
                          <Show when={c.base_url}>
                            {(url) => <p class="font-mono text-muted-foreground">{url()}</p>}
                          </Show>
                        </Td>
                        <Td>
                          {KIND_WORDS[c.kind] ?? c.kind}
                          <Show when={c.app_id}>
                            {(app) => (
                              <p class="text-muted-foreground">
                                through {appList().find((a) => a.id === app())?.name ?? "your App"}
                              </p>
                            )}
                          </Show>
                          <Show when={c.login}>
                            {(login) => <p class="text-muted-foreground">as {login()}</p>}
                          </Show>
                          <Show when={c.public_key}>
                            {(key) => (
                              <div class="mt-1">
                                <p class="text-muted-foreground">Add as a read-only deploy key:</p>
                                <Copyable value={key()} label="public key" />
                              </div>
                            )}
                          </Show>
                        </Td>
                        <Td>
                          <StatusChip tone={status().tone} label={status().label} />
                        </Td>
                        <Td class="whitespace-nowrap text-muted-foreground">
                          {formatDateTime(c.created_at)}
                        </Td>
                        <Td align="right">
                          <Show when={manage()}>
                            <div class="flex justify-end gap-2">
                              <Show when={c.kind === "oauth_app"}>
                                <Button
                                  size="sm"
                                  variant={c.status === "ok" ? "ghost" : "default"}
                                  onClick={() => startAuthorize(c)}
                                >
                                  Authorize
                                  <span class="sr-only"> {c.label || c.id}</span>
                                </Button>
                              </Show>
                              <Show when={c.status === "host_key_changed"}>
                                <Button size="sm" onClick={() => setAccepting(c)}>
                                  Accept host key
                                  <span class="sr-only"> {c.label || c.id}</span>
                                </Button>
                              </Show>
                              <Button size="sm" variant="ghost" onClick={() => setRemoving(c)}>
                                Disconnect
                                <span class="sr-only"> {c.label || c.id}</span>
                              </Button>
                            </div>
                          </Show>
                        </Td>
                      </Tr>
                    );
                  }}
                </For>
              </tbody>
            </Table>
            <Browse connections={connections().filter((c) => c.status === "ok")} />
          </Show>
        )}
      </Loaded>
      <Show when={apps.state === "ready" || apps.state === "refreshing"}>
        <AppsSection apps={appList()} manage={manage()} onChange={appsQuery.refetch} />
      </Show>
      <Show when={removing()}>
        {(c) => (
          <ConfirmByName
            open
            onOpenChange={(open) => {
              if (!open) setRemoving(null);
            }}
            title="Disconnect this Git host?"
            name={c().label || c().id}
            confirmLabel="Disconnect"
            cli={`ever-one sources disconnect ${c().id}`}
            onConfirm={() => disconnect(c())}
          >
            <p>
              Resources that build through it stop learning of new commits and can no longer be
              cloned until they name another connection. The host keeps its repositories.
            </p>
          </ConfirmByName>
        )}
      </Show>
    </>
  );
}
