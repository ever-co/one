import {
  api,
  me,
  problemMessage,
  refreshSession,
  scopedWorkspace,
  useLiveQuery,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  LinkButton,
  Loaded,
  NativeSelect,
  PageHeader,
  Section,
  Table,
  Td,
  THead,
  Th,
  Switch as Toggle,
  Tr,
  toast,
} from "@ever-one/ui";
import KeyRound from "lucide-solid/icons/key-round";
import Plus from "lucide-solid/icons/plus";
import RefreshCw from "lucide-solid/icons/refresh-cw";
import { type Accessor, createMemo, createResource, createSignal, For, Show } from "solid-js";
import {
  type Config,
  type Created,
  type Domain,
  defaultJitRole,
  domainNameError,
  domainView,
  type EmailTrust,
  enforcement,
  identityName,
  issuerError,
  jitRoleOptions,
  type LinkedIdentity,
  methodOf,
  nextCheck,
  normalizeDomain,
  type Refreshed,
  type Role,
  redirectUriShown,
  sessionHoursError,
  statusView,
  type TeamSso as TeamSsoData,
  TOKEN_AUTH,
  type TokenAuth,
  teamPath,
  testUrl,
  tokenAuthLabel,
  unconnected,
  unconnectedWarning,
  viaLabel,
} from "../model";
import { act, type Confirmation, ConfirmDialog, CopyField } from "../parts";

// ── /settings/sso ───────────────────────────────────────────────────────────

/** A team member, as `GET /v1/teams/current/members` lists them (for the not-connected list). */
interface Member {
  account_id: string;
  name: string;
  email: string;
}

type Confirm = (confirmation: Confirmation) => void;

/** Fetches what a section may live without: a failure leaves it out rather than breaking the page. */
async function optional<T>(load: () => Promise<T>): Promise<T | null> {
  try {
    return (await load()) ?? null;
  } catch {
    return null;
  }
}

export default function TeamSso() {
  const workspaceId = () => me()?.workspace.id ?? "";
  const topics = () => (workspaceId() ? [`team:${workspaceId()}`] : []);
  const [data, { refetch }] = useLiveQuery(() => api.get<TeamSsoData>(teamPath()), topics);
  const [confirmation, setConfirmation] = createSignal<Confirmation | null>(null);
  const status = () => {
    const config = data.error ? null : data()?.config;
    return config ? statusView(config.status) : null;
  };

  return (
    <>
      <PageHeader
        title="Single sign-on"
        description="Members of this team sign in through your own identity provider (OIDC): Okta, Microsoft Entra ID, Google Workspace, Keycloak and others."
        icon={<KeyRound class="h-4 w-4" />}
        actions={
          <>
            <Show when={!data.error && data()?.enforced}>
              <Badge tone="primary">Required</Badge>
            </Show>
            <Show when={status()}>{(s) => <Badge tone={s().tone}>{s().label}</Badge>}</Show>
          </>
        }
      />
      <Loaded resource={data} subject="single sign-on" onRetry={refetch}>
        {(d) => (
          <>
            <ProviderStep data={d()} onChange={refetch} />
            <Show
              when={d().config}
              fallback={
                <p class="text-sm text-muted-foreground">
                  Next, once the provider is saved: the email domains it covers, who may join by
                  signing in, and requiring it for everyone.
                </p>
              }
            >
              {(config) => (
                <Configured
                  data={d}
                  config={config}
                  topics={topics}
                  onChange={refetch}
                  confirm={setConfirmation}
                />
              )}
            </Show>
          </>
        )}
      </Loaded>
      <Show when={confirmation()} keyed>
        {(c) => <ConfirmDialog confirmation={c} onClose={() => setConfirmation(null)} />}
      </Show>
    </>
  );
}

/** Steps 2–4 and the danger zone: they exist once the draft does. */
function Configured(props: {
  data: Accessor<TeamSsoData>;
  config: Accessor<Config>;
  topics: () => string[];
  onChange: () => void;
  confirm: Confirm;
}) {
  const [identities, { refetch: refetchIdentities }] = useLiveQuery(
    () => api.get<LinkedIdentity[]>(teamPath("/identities")),
    props.topics,
  );
  const changed = () => {
    props.onChange();
    refetchIdentities();
  };
  return (
    <>
      <DomainsStep
        data={props.data()}
        config={props.config()}
        onChange={changed}
        confirm={props.confirm}
      />
      <MembersStep
        data={props.data()}
        config={props.config()}
        identities={identities.error ? [] : (identities() ?? [])}
        loading={identities.loading}
        onChange={changed}
        confirm={props.confirm}
      />
      <EnforcementStep
        data={props.data()}
        config={props.config()}
        onChange={changed}
        confirm={props.confirm}
      />
      <DangerZone config={props.config()} onChange={changed} confirm={props.confirm} />
    </>
  );
}

// ── 1. the identity provider ────────────────────────────────────────────────

function ProviderStep(props: { data: TeamSsoData; onChange: () => void }) {
  return (
    <Section
      title="1. Identity provider"
      description="Register Ever One as an OIDC web application at your identity provider, then enter what it gives you."
    >
      <Show when={props.data.config} fallback={<CreateProvider onCreated={props.onChange} />}>
        {(config) => (
          <ProviderDetails
            config={config()}
            redirectUri={redirectUriShown(props.data)}
            onChange={props.onChange}
          />
        )}
      </Show>
    </Section>
  );
}

function CreateProvider(props: { onCreated: () => void }) {
  const [label, setLabel] = createSignal("");
  const [issuer, setIssuer] = createSignal("");
  const [clientId, setClientId] = createSignal("");
  const [secret, setSecret] = createSignal("");
  const [tokenAuth, setTokenAuth] = createSignal<TokenAuth>("client_secret_basic");
  const [touched, setTouched] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const issuerProblem = () => (touched() ? issuerError(issuer()) : null);
  const missing = () => {
    if (!label().trim()) return "Name the provider: members see it on the sign-in button.";
    if (!clientId().trim()) return "Enter the client ID your identity provider gave you.";
    if (tokenAuth() !== "none" && !secret()) {
      return "Enter the client secret, or choose None for a public client.";
    }
    return null;
  };

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setTouched(true);
    setError(null);
    const problem = issuerError(issuer()) ?? missing();
    if (problem) {
      setError(problem);
      return;
    }
    setBusy(true);
    try {
      await api.post<Created>(teamPath(), {
        label: label().trim(),
        issuer: issuer().trim(),
        client_id: clientId().trim(),
        client_secret: tokenAuth() === "none" ? undefined : secret(),
        token_auth: tokenAuth(),
      });
      setSecret("");
      toast("Provider saved as a draft", {
        description: "Register the redirect URI at your identity provider, then test it.",
        tone: "success",
      });
      props.onCreated();
    } catch (e) {
      setError(problemMessage(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <form class="max-w-xl space-y-4" onSubmit={submit} novalidate>
      <Show when={error()}>
        <Alert tone="danger" title="Not saved">
          {error()}
        </Alert>
      </Show>
      <Field label="Name" for="sso-label" hint="The button reads Continue with this name.">
        <Input
          id="sso-label"
          maxLength={60}
          placeholder="Acme SSO"
          value={label()}
          onInput={(e) => setLabel(e.currentTarget.value)}
        />
      </Field>
      <Field
        label="Issuer URL"
        for="sso-issuer"
        hint="Exactly as your provider's discovery document names it, e.g. https://acme.okta.com."
        error={issuerProblem()}
      >
        <Input
          id="sso-issuer"
          type="url"
          autocomplete="off"
          spellcheck={false}
          placeholder="https://login.acme.com"
          maxLength={2048}
          value={issuer()}
          aria-invalid={issuerProblem() !== null}
          onInput={(e) => setIssuer(e.currentTarget.value)}
          onBlur={() => setTouched(issuer() !== "")}
        />
      </Field>
      <Field label="Client ID" for="sso-client-id">
        <Input
          id="sso-client-id"
          autocomplete="off"
          spellcheck={false}
          value={clientId()}
          onInput={(e) => setClientId(e.currentTarget.value)}
        />
      </Field>
      <Field label="Client authentication" for="sso-token-auth">
        <NativeSelect
          id="sso-token-auth"
          value={tokenAuth()}
          onChange={(e) => setTokenAuth(e.currentTarget.value as TokenAuth)}
        >
          <For each={TOKEN_AUTH}>{(t) => <option value={t.value}>{t.label}</option>}</For>
        </NativeSelect>
      </Field>
      <Show when={tokenAuth() !== "none"}>
        <Field
          label="Client secret"
          for="sso-secret"
          hint="Kept sealed and never shown again; you can replace it later."
        >
          <Input
            id="sso-secret"
            type="password"
            autocomplete="new-password"
            value={secret()}
            onInput={(e) => setSecret(e.currentTarget.value)}
          />
        </Field>
      </Show>
      <Button type="submit" loading={busy()}>
        Save draft
      </Button>
    </form>
  );
}

function ProviderDetails(props: {
  config: Config;
  redirectUri: string | null;
  onChange: () => void;
}) {
  const [label, setLabel] = createSignal(props.config.label);
  const [hours, setHours] = createSignal(String(props.config.session_hours));
  const [secret, setSecret] = createSignal("");
  const [refreshing, setRefreshing] = createSignal(false);
  const hoursProblem = () => sessionHoursError(Number(hours()));

  const save = async (event: SubmitEvent) => {
    event.preventDefault();
    const body: { label?: string; session_hours?: number } = {};
    if (label().trim() && label().trim() !== props.config.label) body.label = label().trim();
    if (!hoursProblem() && Number(hours()) !== props.config.session_hours) {
      body.session_hours = Number(hours());
    }
    if (!body.label && body.session_hours === undefined) return;
    if (await act("Could not save", () => api.patch<Config>(teamPath(), body))) {
      toast("Saved", { tone: "success" });
      props.onChange();
    }
  };

  const rotate = async () => {
    if (!secret()) return;
    const ok = await act("Could not replace the secret", () =>
      api.patch<Config>(teamPath(), { client_secret: secret() }),
    );
    if (ok) {
      setSecret("");
      toast("Client secret replaced", {
        description: "Sessions through this provider keep working.",
        tone: "success",
      });
      props.onChange();
    }
  };

  const refresh = async () => {
    setRefreshing(true);
    try {
      const result = await api.post<Refreshed>(teamPath("/refresh"));
      if (result.ok) toast("The discovery document checks out", { tone: "success" });
      else {
        toast("The discovery document did not check out", {
          description: result.reason,
          tone: "danger",
        });
      }
      props.onChange();
    } catch (error) {
      toast("Could not check the provider", { description: problemMessage(error), tone: "danger" });
    } finally {
      setRefreshing(false);
    }
  };

  return (
    <div class="space-y-6">
      <dl class="grid gap-x-6 gap-y-3 text-sm sm:grid-cols-[minmax(0,auto)_minmax(0,1fr)]">
        <dt class="text-muted-foreground">Issuer</dt>
        <dd class="break-all font-mono text-xs">{props.config.issuer}</dd>
        <dt class="text-muted-foreground">Client ID</dt>
        <dd class="break-all font-mono text-xs">{props.config.client_id}</dd>
        <dt class="text-muted-foreground">Client authentication</dt>
        <dd>{tokenAuthLabel(props.config.token_auth)}</dd>
        <dt class="text-muted-foreground">Client secret</dt>
        <dd>{props.config.has_secret ? "Set (sealed)" : "None"}</dd>
        <dt class="text-muted-foreground">Discovery checked</dt>
        <dd class="flex flex-wrap items-center gap-2">
          {props.config.metadata_checked_at
            ? formatDateTime(props.config.metadata_checked_at)
            : "Never"}
          <Button size="sm" variant="ghost" loading={refreshing()} onClick={() => void refresh()}>
            <RefreshCw class="h-3.5 w-3.5" /> Check again
          </Button>
        </dd>
      </dl>
      <p class="text-xs text-muted-foreground">
        The issuer and client ID never change: identities from one never carry over to another. To
        use another, delete this provider below and add the new one.
      </p>

      <Show when={props.redirectUri}>
        {(uri) => (
          <div class="space-y-4 rounded-lg border border-border p-4">
            <CopyField
              id="sso-redirect-uri"
              label="Redirect URI"
              value={uri()}
              hint="Register this exact URI at your identity provider (sign-in redirect / callback URL)."
            />
            <Show
              when={!scopedWorkspace()}
              fallback={
                <p class="text-sm text-muted-foreground">
                  Test and connect needs your full sign-in. This session is for this team only: sign
                  out, then sign in your usual way to run it.
                </p>
              }
            >
              <div class="flex flex-wrap items-center gap-3">
                {/* A server route: `rel="external"` keeps the router from opening it in the app. */}
                <LinkButton href={testUrl(props.config)} rel="external">
                  <KeyRound class="h-4 w-4" /> Test and connect my account
                </LinkButton>
                <span class="text-xs text-muted-foreground">
                  Signs you in through {props.config.label} and connects it to your account. The
                  first sign-in that works makes the provider active.
                </span>
              </div>
            </Show>
          </div>
        )}
      </Show>

      <form class="grid max-w-xl gap-4 sm:grid-cols-2" onSubmit={save}>
        <Field label="Name" for="sso-edit-label" hint="On the Continue with … button.">
          <Input
            id="sso-edit-label"
            maxLength={60}
            value={label()}
            onInput={(e) => setLabel(e.currentTarget.value)}
          />
        </Field>
        <Field
          label="Session length (hours)"
          for="sso-hours"
          hint="1 to 720. Sessions and proofs through it last this long."
          error={hoursProblem()}
        >
          <Input
            id="sso-hours"
            type="number"
            min={1}
            max={720}
            step={1}
            value={hours()}
            aria-invalid={hoursProblem() !== null}
            onInput={(e) => setHours(e.currentTarget.value)}
          />
        </Field>
        <div class="sm:col-span-2">
          <Button type="submit" variant="secondary">
            Save
          </Button>
        </div>
      </form>

      <Show when={props.config.token_auth !== "none"}>
        <form
          class="flex max-w-xl items-start gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            void rotate();
          }}
        >
          <div class="flex-1">
            <Field
              label="Replace the client secret"
              for="sso-rotate"
              hint="For a rotation at your identity provider; nobody is signed out."
            >
              <Input
                id="sso-rotate"
                type="password"
                autocomplete="new-password"
                value={secret()}
                onInput={(e) => setSecret(e.currentTarget.value)}
              />
            </Field>
          </div>
          <Button type="submit" variant="secondary" class="mt-6" disabled={!secret()}>
            Replace
          </Button>
        </form>
      </Show>
    </div>
  );
}

// ── 2. domains ──────────────────────────────────────────────────────────────

function DomainsStep(props: {
  data: TeamSsoData;
  config: Config;
  onChange: () => void;
  confirm: Confirm;
}) {
  const [name, setName] = createSignal("");
  const [touched, setTouched] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const problem = () => (touched() ? domainNameError(name()) : null);

  const add = async (event: SubmitEvent) => {
    event.preventDefault();
    setTouched(true);
    if (domainNameError(name())) return;
    setBusy(true);
    const ok = await act("Could not add the domain", () =>
      api.post<Domain>(teamPath("/domains"), { name: normalizeDomain(name()) }),
    );
    setBusy(false);
    if (ok) {
      setName("");
      setTouched(false);
      toast("Domain added", { description: "Add its TXT record, then verify.", tone: "success" });
      props.onChange();
    }
  };

  const [savingTrust, setSavingTrust] = createSignal(false);
  const setTrust = async (select: HTMLSelectElement) => {
    const saved = props.config.email_trust;
    const trust = select.value as EmailTrust;
    if (trust === saved) return;
    setSavingTrust(true);
    const ok = await act("Could not save", () =>
      api.patch<Config>(teamPath(), { email_trust: trust }),
    );
    setSavingTrust(false);
    if (ok) props.onChange();
    // Nothing changed on the server, so the select shows what is saved again.
    else select.value = saved;
  };

  return (
    <Section
      title="2. Email domains"
      description="Prove each domain your members' addresses use with a DNS TXT record. People in a verified domain can then join by signing in, and their address is trusted. Without domains, members join by invitation and connect from their own account."
    >
      <div class="space-y-6">
        <Show
          when={props.data.domains.length > 0}
          fallback={<p class="text-sm text-muted-foreground">No domains yet.</p>}
        >
          <ul class="space-y-4">
            <For each={props.data.domains}>
              {(domain) => (
                <DomainRow domain={domain} onChange={props.onChange} confirm={props.confirm} />
              )}
            </For>
          </ul>
        </Show>
        <form class="flex max-w-xl items-start gap-2" onSubmit={add} novalidate>
          <div class="flex-1">
            <Field label="Add a domain" for="sso-domain" error={problem()}>
              <Input
                id="sso-domain"
                autocomplete="off"
                spellcheck={false}
                placeholder="acme.com"
                value={name()}
                aria-invalid={problem() !== null}
                onInput={(e) => setName(e.currentTarget.value)}
              />
            </Field>
          </div>
          <Button type="submit" variant="secondary" class="mt-6" loading={busy()}>
            <Plus class="h-4 w-4" /> Add
          </Button>
        </form>
        <Field
          label="Trust an address when"
          for="sso-email-trust"
          hint="Microsoft Entra ID sends no email_verified claim: choose the second for a tenant-specific issuer."
        >
          <NativeSelect
            id="sso-email-trust"
            class="max-w-xl"
            value={props.config.email_trust}
            disabled={savingTrust()}
            onChange={(e) => void setTrust(e.currentTarget)}
          >
            <option value="claim">The identity provider marks it verified (email_verified)</option>
            <option value="domain">It is in one of the verified domains above</option>
          </NativeSelect>
        </Field>
      </div>
    </Section>
  );
}

function DomainRow(props: { domain: Domain; onChange: () => void; confirm: Confirm }) {
  const [verifying, setVerifying] = createSignal(false);
  const view = () => domainView(props.domain.status);
  const next = () => nextCheck(props.domain);
  const nextAt = () => {
    const check = next();
    return check.kind === "next" ? check.at : null;
  };
  const path = () => teamPath(`/domains/${encodeURIComponent(props.domain.id)}`);
  const slug = () => props.domain.id.replace(/[^a-zA-Z0-9_-]/g, "");

  const verify = async () => {
    setVerifying(true);
    try {
      const domain = await api.post<Domain>(`${path()}/verify`);
      if (domain.status === "verified") toast(`${domain.name} is verified`, { tone: "success" });
      else {
        toast(`${domain.name} is not verified yet`, {
          description: "The TXT record was not found. DNS changes can take a while to appear.",
          tone: "danger",
        });
      }
      props.onChange();
    } catch (error) {
      toast("Could not verify", { description: problemMessage(error), tone: "danger" });
    } finally {
      setVerifying(false);
    }
  };

  const remove = () =>
    props.confirm({
      title: `Remove ${props.domain.name}?`,
      description:
        "People with addresses in it can no longer join by signing in. Members already connected keep their connection.",
      action: "Remove",
      destructive: true,
      run: async () => {
        await api.delete(path());
        toast("Domain removed");
        props.onChange();
      },
      failure: "Could not remove the domain",
    });

  return (
    <li class="space-y-3 rounded-lg border border-border p-4">
      <div class="flex flex-wrap items-center justify-between gap-3">
        <div class="flex min-w-0 items-center gap-2">
          <span class="truncate font-medium">{props.domain.name}</span>
          <Badge tone={view().tone}>{view().label}</Badge>
        </div>
        <div class="flex gap-2">
          <Show when={props.domain.status !== "verified"}>
            <Button
              size="sm"
              variant="secondary"
              loading={verifying()}
              onClick={() => void verify()}
            >
              Verify
            </Button>
          </Show>
          <Button size="sm" variant="ghost" onClick={remove}>
            Remove
          </Button>
        </div>
      </div>
      <p class="text-xs text-muted-foreground">
        <Show when={props.domain.verified_at} fallback="Not verified yet.">
          Verified {formatDateTime(props.domain.verified_at)}.
        </Show>{" "}
        Last checked {formatDateTime(props.domain.last_checked_at)}
        <Show when={nextAt()}>{(at) => <>; next check {at().toLocaleString()}</>}</Show>.
        <Show when={next().kind === "stopped"}>
          {" "}
          It is no longer checked automatically. Once the TXT record is in place, select Verify.
        </Show>
      </p>
      <div class="grid gap-3 sm:grid-cols-2">
        <CopyField
          id={`sso-txt-name-${slug()}`}
          label="TXT record name"
          value={props.domain.record_name}
        />
        <CopyField
          id={`sso-txt-value-${slug()}`}
          label="TXT record value"
          value={props.domain.record_value}
        />
      </div>
    </li>
  );
}

// ── 3. members ──────────────────────────────────────────────────────────────

function MembersStep(props: {
  data: TeamSsoData;
  config: Config;
  identities: LinkedIdentity[];
  loading: boolean;
  onChange: () => void;
  confirm: Confirm;
}) {
  const [roles] = createResource(() =>
    optional(() => api.get<{ roles: Role[] }>("/v1/teams/current/roles")),
  );
  const [members] = createResource(() =>
    optional(() => api.get<Member[]>("/v1/teams/current/members")),
  );
  const options = createMemo(() => jitRoleOptions(roles()?.roles, props.config.jit_role));
  const jit = () => props.config.jit_role !== null;
  const notConnected = createMemo(() => {
    const linked = new Set(props.identities.filter((i) => !i.removed).map((i) => i.account_id));
    return (members() ?? []).filter((m) => !linked.has(m.account_id));
  });

  const [savingJit, setSavingJit] = createSignal(false);
  /** The role the select shows for what is saved. */
  const savedRole = () => props.config.jit_role ?? defaultJitRole(options()) ?? "";
  /** Saves `role`; `select` is the role select when it made the change. */
  const setJit = async (role: string | null, select?: HTMLSelectElement) => {
    if (role === props.config.jit_role) return;
    setSavingJit(true);
    const ok = await act("Could not save", () => api.patch<Config>(teamPath(), { jit_role: role }));
    setSavingJit(false);
    if (!ok) {
      // Nothing changed on the server, so the select shows the saved role again.
      if (select) select.value = savedRole();
      return;
    }
    toast(role ? "New members can join by signing in" : "Invitations only", {
      tone: "success",
    });
    props.onChange();
  };

  const unlink = (identity: LinkedIdentity) =>
    props.confirm({
      title: `Unlink ${identityName(identity)}?`,
      description: `Their sessions through ${props.config.label}, and API keys issued under it, end now. They can connect again by signing in with ${props.config.label}.`,
      action: "Unlink",
      destructive: true,
      run: async () => {
        await api.delete(teamPath(`/identities/${encodeURIComponent(identity.account_id)}`));
        toast("Unlinked");
        props.onChange();
      },
      failure: "Could not unlink",
    });

  return (
    <Section
      title="3. Members"
      description={`${props.data.linked} of ${props.data.members} members have connected ${props.config.label}.`}
    >
      <div class="space-y-6">
        <div class="space-y-3">
          <Toggle
            checked={jit()}
            disabled={options().length === 0 || savingJit()}
            label="Let people in a verified domain join this team by signing in"
            onChange={(on) =>
              void setJit(on ? (props.config.jit_role ?? defaultJitRole(options())) : null)
            }
          />
          <div class="flex max-w-md items-center gap-3">
            <label for="sso-jit-role" class="shrink-0 text-sm text-muted-foreground">
              They join as
            </label>
            <NativeSelect
              id="sso-jit-role"
              value={savedRole()}
              disabled={!jit() || options().length === 0 || savingJit()}
              onChange={(e) => void setJit(e.currentTarget.value, e.currentTarget)}
            >
              <For each={options()}>{(o) => <option value={o.value}>{o.label}</option>}</For>
            </NativeSelect>
          </div>
          <p class="text-xs text-muted-foreground">
            Never as owner or admin. A pending invitation lets its invitee in with the invitation's
            role either way; turned off, only invited people can join.
          </p>
        </div>

        <Show
          when={props.identities.length > 0}
          fallback={
            <EmptyState
              title="No one has connected yet"
              description={`Members connect with Test and connect, or when ${props.config.label} is required and they continue with it.`}
            />
          }
        >
          <Table>
            <THead>
              <tr>
                <Th>Member</Th>
                <Th>How</Th>
                <Th>Connected</Th>
                <Th align="right">
                  <span class="sr-only">Actions</span>
                </Th>
              </tr>
            </THead>
            <tbody>
              <For each={props.identities}>
                {(identity) => (
                  <Tr>
                    <Td>
                      <span class="block font-medium">{identityName(identity)}</span>
                      <Show when={identity.name?.trim() && identity.email}>
                        {(email) => (
                          <span class="block text-xs text-muted-foreground">{email()}</span>
                        )}
                      </Show>
                    </Td>
                    <Td class="text-muted-foreground">
                      {viaLabel(identity.via)}
                      <Show when={identity.removed}>
                        <Badge tone="warning" class="ml-2">
                          left the team
                        </Badge>
                      </Show>
                    </Td>
                    <Td class="text-muted-foreground">{formatDateTime(identity.linked_at)}</Td>
                    <Td align="right">
                      <Button size="sm" variant="ghost" onClick={() => unlink(identity)}>
                        Unlink
                      </Button>
                    </Td>
                  </Tr>
                )}
              </For>
            </tbody>
          </Table>
        </Show>
        <Show when={!props.loading && notConnected().length > 0}>
          <div>
            <p class="mb-2 text-xs font-medium">Not connected yet</p>
            <ul class="flex flex-wrap gap-2 text-sm">
              <For each={notConnected()}>
                {(m) => (
                  <li class="rounded-md border border-border px-2 py-1">{m.name || m.email}</li>
                )}
              </For>
            </ul>
          </div>
        </Show>
      </div>
    </Section>
  );
}

// ── 4. enforcement ──────────────────────────────────────────────────────────

function EnforcementStep(props: {
  data: TeamSsoData;
  config: Config;
  onChange: () => void;
  confirm: Confirm;
}) {
  // Whether this browser session holds the method: being connected from another one is not enough.
  const state = () =>
    enforcement({
      config: props.config,
      enforced: props.data.enforced,
      sessionSatisfies: props.data.session_satisfies === true,
    });
  const team = () => me()?.workspace.name ?? "this team";
  const waiting = () => unconnectedWarning(unconnected(props.data));
  const otherRequirement = () =>
    props.data.required && props.data.required !== methodOf(props.config.id)
      ? props.data.required
      : null;

  const set = (enforced: boolean) =>
    props.confirm(
      enforced
        ? {
            title: `Require ${props.config.label}?`,
            description: `Everyone in ${team()} must sign in with ${props.config.label} before anything here opens; others see a prompt to continue with it. ${waiting() ?? ""} API keys issued before now stop working in ${team()}.`,
            action: `Require ${props.config.label}`,
            run: async () => {
              await api.put(teamPath("/enforcement"), { enforced: true });
              toast(`${team()} now requires ${props.config.label}`, { tone: "success" });
              await refreshSession();
              props.onChange();
            },
            failure: "Could not require it",
          }
        : {
            title: `Stop requiring ${props.config.label}?`,
            description: `Members can act in ${team()} with any sign-in method again. Sessions through ${props.config.label} keep working.`,
            action: "Stop requiring it",
            destructive: true,
            run: async () => {
              await api.put(teamPath("/enforcement"), { enforced: false });
              toast(`${team()} no longer requires ${props.config.label}`);
              await refreshSession();
              props.onChange();
            },
            failure: "Could not stop requiring it",
          },
    );

  return (
    <Section
      title="4. Enforcement"
      description={`Require ${props.config.label} for everything in ${team()}: the web app, API keys, the CLI and MCP clients.`}
    >
      <div class="space-y-4">
        <Toggle
          checked={props.data.enforced}
          disabled={!state().canToggle}
          label={`Require ${props.config.label} in ${team()}`}
          onChange={set}
        />
        <Show when={state().reason}>
          {(reason) => <p class="text-sm text-muted-foreground">{reason()}</p>}
        </Show>
        <Show when={waiting()}>
          {(text) => (
            <Alert tone="warning" title={text()}>
              <p class="mt-1">
                {props.data.enforced
                  ? "They see a prompt to continue with it on their next visit."
                  : "Once it is required, they see a prompt to continue with it on their next visit."}
              </p>
            </Alert>
          )}
        </Show>
        <Show when={otherRequirement()}>
          {(other) => (
            <Alert title={`This team requires ${other()} now`}>
              <p class="mt-1">Requiring {props.config.label} replaces it.</p>
            </Alert>
          )}
        </Show>
        <p class="text-xs text-muted-foreground">
          The team's owner can always turn this off, from any sign-in, so an outage at your identity
          provider never locks the team out.
        </p>
      </div>
    </Section>
  );
}

// ── danger zone ─────────────────────────────────────────────────────────────

function DangerZone(props: { config: Config; onChange: () => void; confirm: Confirm }) {
  const remove = () =>
    props.confirm({
      title: `Delete ${props.config.label}?`,
      description: `Everyone signed in through it is signed out, members' connections and the API keys issued under it are revoked, and the team stops requiring it. This cannot be undone.`,
      action: "Delete provider",
      destructive: true,
      run: async () => {
        await api.delete(teamPath());
        toast(`${props.config.label} deleted`);
        await refreshSession();
        props.onChange();
      },
      failure: "Could not delete the provider",
    });
  return (
    <Section
      title="Danger zone"
      description="Deleting the provider is also how you move to another issuer or client ID."
    >
      <Button variant="destructive" onClick={remove}>
        Delete {props.config.label}
      </Button>
    </Section>
  );
}
