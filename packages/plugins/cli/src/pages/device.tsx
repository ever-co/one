/**
 * `/device` — approve the `0` CLI's device login (RFC 8628). The terminal shows a code and opens
 * this page with `?code=…`; without one, the person types it. Approving binds the CLI's key to the
 * active team, narrowed to the scopes left ticked and never beyond the person's role. GitHub
 * access (`github:token`, spec 009) can be unticked, and cannot be ticked by a role without it.
 */
import {
  api,
  can,
  classifyProblem,
  me,
  problemMessage,
  scopedWorkspace,
  switchWorkspace,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Card,
  CardContent,
  EmptyState,
  Field,
  Input,
  Loading,
  NativeSelect,
  PageHeader,
  ProblemState,
  toast,
} from "@ever-one/ui";
import CircleCheck from "lucide-solid/icons/circle-check";
import CircleX from "lucide-solid/icons/circle-x";
import SquareTerminal from "lucide-solid/icons/square-terminal";
import TimerOff from "lucide-solid/icons/timer-off";
import {
  createEffect,
  createResource,
  createSignal,
  For,
  type JSX,
  Match,
  on,
  onCleanup,
  Show,
  Switch,
} from "solid-js";

// ── API shape ───────────────────────────────────────────────────────────────

interface DeviceRequest {
  user_code: string;
  scopes: string[];
  permissions: string[];
  /** What each requested scope grants. */
  scope_permissions?: Record<string, string[]>;
  status: "pending" | "approved" | "denied" | "consumed";
  expires_at: string;
}

// ── helpers ─────────────────────────────────────────────────────────────────

/** `abcd efgh` → `ABCD-EFGH`: letters and digits, upper case, a hyphen after the fourth. */
export function formatUserCode(input: string): string {
  const chars = input
    .toUpperCase()
    .replace(/[^A-Z0-9]/g, "")
    .slice(0, 8);
  return chars.length > 4 ? `${chars.slice(0, 4)}-${chars.slice(4)}` : chars;
}

const COMPLETE = /^[A-Z0-9]{4}-[A-Z0-9]{4}$/;

/** What each scope the CLI can ask for means, in plain words. */
const SCOPES: Record<string, { title: string; description: string }> = {
  "project:read": {
    title: "Read your projects",
    description: "See projects and their deployments, logs, domains, secret names and compute.",
  },
  "project:deploy": {
    title: "Deploy",
    description:
      "Start, promote, roll back and cancel deployments, attach domains and set secrets.",
  },
  "project:secrets": {
    title: "Read secret values",
    description: "Export secret values (0 env pull --resolve), where your role allows it.",
  },
  "github:token": {
    title: "Act on GitHub as you",
    description: "Let 0 and 0 ui get your own GitHub token from Ever. Each request is logged.",
  },
};

/** The permission a scope needs from the approver's role before it can be ticked. */
const NEEDS: Record<string, string> = { "github:token": "ever-auth:use" };

const PERMISSIONS: Record<string, string> = {
  "projects:read": "See projects",
  "deployments:read": "See deployments",
  "logs:read": "Read logs",
  "domains:read": "See domains",
  "secrets:read": "See which secrets exist (not their values)",
  "compute:read": "See compute settings",
  "tasks:read": "See tasks",
  "deployments:create": "Start deployments",
  "deployments:write": "Promote, roll back and cancel deployments",
  "domains:write": "Add, verify and attach domains",
  "secrets:write": "Set and replace secrets",
  "secrets:manage": "Read and export secret values",
  "ever-auth:use": "Get your GitHub token",
};

/** "in 12 minutes", "in 40 seconds"; `null` once it has passed. */
function remaining(ms: number): string | null {
  if (ms <= 0) return null;
  const seconds = Math.ceil(ms / 1000);
  if (seconds < 60) return `in ${seconds} ${seconds === 1 ? "second" : "seconds"}`;
  const minutes = Math.ceil(seconds / 60);
  return `in ${minutes} ${minutes === 1 ? "minute" : "minutes"}`;
}

/** A signal of the current time, ticking every second while mounted. */
function useNow() {
  const [now, setNow] = createSignal(Date.now());
  const timer = setInterval(() => setNow(Date.now()), 1000);
  onCleanup(() => clearInterval(timer));
  return now;
}

// ── the page ────────────────────────────────────────────────────────────────

export default function DevicePage() {
  const [params, setParams] = useSearchParams();
  const code = () => formatUserCode(typeof params.code === "string" ? params.code : "");
  return (
    <div class="mx-auto max-w-xl">
      <PageHeader
        title="Approve CLI login"
        description="Sign the 0 CLI in to Ever One, as you."
        icon={<SquareTerminal class="h-4 w-4" />}
      />
      <Show
        when={COMPLETE.test(code()) ? code() : null}
        keyed
        fallback={<EnterCode initial={code()} onSubmit={(c) => setParams({ code: c })} />}
      >
        {(c) => <Approval code={c} onOtherCode={() => setParams({ code: undefined })} />}
      </Show>
    </div>
  );
}

/** No code in the link: the person types the one their terminal shows. */
function EnterCode(props: { initial: string; onSubmit: (code: string) => void }) {
  const [value, setValue] = createSignal(props.initial);
  return (
    <Card>
      <CardContent class="pt-5">
        <form
          class="space-y-4"
          onSubmit={(event) => {
            event.preventDefault();
            if (COMPLETE.test(value())) props.onSubmit(value());
          }}
        >
          <Field
            label="Code"
            for="device-code"
            hint="The eight characters 0 login shows in your terminal."
          >
            <Input
              id="device-code"
              required
              autofocus
              autocomplete="one-time-code"
              autocapitalize="characters"
              spellcheck={false}
              maxLength={9}
              placeholder="ABCD-EFGH"
              class="font-mono text-lg tracking-widest uppercase"
              value={value()}
              onInput={(e) => {
                const formatted = formatUserCode(e.currentTarget.value);
                e.currentTarget.value = formatted;
                setValue(formatted);
              }}
            />
          </Field>
          <div class="flex justify-end">
            <Button type="submit" disabled={!COMPLETE.test(value())}>
              Continue
            </Button>
          </div>
        </form>
      </CardContent>
    </Card>
  );
}

/** One request: what the CLI asks for, and the decision. */
function Approval(props: { code: string; onOtherCode: () => void }) {
  // Wait for the session: a signed-out visitor is sent to sign-in (and back) by the shell.
  const [request, { refetch }] = createResource(
    () => (me() ? props.code : null),
    (code) => api.get<DeviceRequest>(`/v1/cli/device?code=${encodeURIComponent(code)}`),
  );
  const [decided, setDecided] = createSignal<"approved" | "denied" | null>(null);

  return (
    <Switch fallback={<Loading />}>
      <Match when={decided()}>
        {(outcome) => <Done outcome={outcome()} team={me()?.workspace.name ?? "your team"} />}
      </Match>
      <Match when={request.error}>
        <Show
          when={classifyProblem(request.error) === "not-found"}
          fallback={<ProblemState error={request.error} subject="CLI logins" onRetry={refetch} />}
        >
          <EmptyState
            icon={<TimerOff class="h-5 w-5" />}
            title="That code didn't work"
            description="It is unknown, already used or expired. Run 0 login again for a new one."
            action={
              <Button variant="secondary" onClick={() => props.onOtherCode()}>
                Enter another code
              </Button>
            }
          />
        </Show>
      </Match>
      <Match when={request()}>
        {(r) => (
          <Show
            when={r().status === "pending"}
            fallback={<AlreadyDecided status={r().status} onOtherCode={props.onOtherCode} />}
          >
            <Pending request={r()} onDecided={setDecided} onStale={refetch} />
          </Show>
        )}
      </Match>
    </Switch>
  );
}

function Pending(props: {
  request: DeviceRequest;
  onDecided: (outcome: "approved" | "denied") => void;
  onStale: () => void;
}) {
  const now = useNow();
  const [busy, setBusy] = createSignal<"approve" | "deny" | "switch" | null>(null);
  const [error, setError] = createSignal<string | null>(null);
  const team = () => me()?.workspace;
  const expiresAt = () => Date.parse(props.request.expires_at);
  const left = () => remaining(expiresAt() - now());
  const allowed = () => can("projects:read");
  /**
   * Whether the approver's role in the active team lets them grant `scope` at all. A team's
   * single sign-on session never grants the person's own GitHub token (spec 011 T-b).
   */
  const grantable = (scope: string) =>
    !NEEDS[scope] || (can(NEEDS[scope]) && !(scope === "github:token" && scopedWorkspace()));
  /** Every requested scope the role can grant, ticked: where each team starts. */
  const initial = () => new Set(props.request.scopes.filter(grantable));
  const [chosen, setChosen] = createSignal<Set<string>>(initial());
  // The choice follows the team: another team means another role, so start over from what that
  // role can grant (a scope it cannot is unticked, one it now can is ticked again).
  createEffect(
    on(
      () => team()?.id,
      () => setChosen(initial()),
      { defer: true },
    ),
  );
  /** What Approve sends: the ticked scopes the active role can grant, never one it cannot. */
  const approved = () => [...chosen()].filter(grantable);
  const toggle = (scope: string) => {
    const next = new Set(chosen());
    if (next.has(scope)) next.delete(scope);
    else next.add(scope);
    setChosen(next);
  };
  const permissions = () => {
    const by = props.request.scope_permissions;
    if (!by) return [...new Set(props.request.permissions)];
    return [...new Set(approved().flatMap((scope) => by[scope] ?? []))];
  };

  const decide = async (approve: boolean) => {
    setBusy(approve ? "approve" : "deny");
    setError(null);
    try {
      await api.post(
        "/v1/cli/device",
        approve
          ? { code: props.request.user_code, approve, scopes: approved() }
          : { code: props.request.user_code, approve },
      );
      props.onDecided(approve ? "approved" : "denied");
    } catch (e) {
      setError(problemMessage(e));
      // Used or expired meanwhile: show what the code is now.
      if (classifyProblem(e) === "not-found") props.onStale();
    } finally {
      setBusy(null);
    }
  };

  const switchTo = async (id: string) => {
    setBusy("switch");
    try {
      await switchWorkspace(id);
    } catch (e) {
      toast("Could not switch teams", { description: problemMessage(e), tone: "danger" });
    } finally {
      setBusy(null);
    }
  };

  return (
    <Card>
      <CardContent class="space-y-6 pt-5">
        <div class="text-center">
          <p class="text-xs font-medium uppercase tracking-wide text-subtle-foreground">Code</p>
          <p class="mt-1 font-mono text-3xl font-semibold tracking-widest">
            {props.request.user_code}
          </p>
          <p class="mt-2 text-sm text-muted-foreground">
            Approve only if you just ran <code>0 login</code> and your terminal shows this code.
          </p>
        </div>

        <Row label="Team">
          <Show
            when={(me()?.workspaces.length ?? 0) > 1}
            fallback={<span class="font-medium">{team()?.name}</span>}
          >
            <NativeSelect
              aria-label="Team to sign in to"
              class="w-56"
              value={team()?.id ?? ""}
              disabled={busy() !== null}
              onChange={(e) => void switchTo(e.currentTarget.value)}
            >
              <For each={me()?.workspaces}>{(w) => <option value={w.id}>{w.name}</option>}</For>
            </NativeSelect>
          </Show>
        </Row>

        <div>
          <p class="mb-2 text-sm font-medium">The CLI asks to</p>
          <ul class="space-y-2">
            <For each={props.request.scopes}>
              {(scope) => (
                <li class="rounded-md border border-border px-3 py-2">
                  <label class="flex items-start gap-3" for={`scope-${scope}`}>
                    <input
                      id={`scope-${scope}`}
                      type="checkbox"
                      class="mt-1"
                      checked={chosen().has(scope) && grantable(scope)}
                      disabled={busy() !== null || !grantable(scope)}
                      aria-describedby={`scope-${scope}-about`}
                      onChange={() => toggle(scope)}
                    />
                    <span>
                      <span class="block text-sm font-medium">{SCOPES[scope]?.title ?? scope}</span>
                      <span id={`scope-${scope}-about`} class="block text-xs text-muted-foreground">
                        {SCOPES[scope]?.description ?? ""}
                        <Show when={!grantable(scope)}>
                          {" "}
                          Your role in {team()?.name ?? "this team"} doesn't include this; ask an
                          admin for <code>{NEEDS[scope]}</code>.
                        </Show>
                      </span>
                    </span>
                  </label>
                </li>
              )}
            </For>
          </ul>
          <Show when={permissions().length > 0}>
            <div class="mt-3 flex flex-wrap gap-1.5">
              <For each={permissions()}>
                {(p) => (
                  <span title={p}>
                    <Badge>{PERMISSIONS[p] ?? p}</Badge>
                  </span>
                )}
              </For>
            </div>
          </Show>
          <p class="mt-3 text-xs text-muted-foreground">
            It acts as you in {team()?.name ?? "this team"} and never does more than your role there
            allows. Revoke it any time under Account → API keys.
          </p>
        </div>

        <Row label="Expires">
          <Show when={left()} fallback={<Badge tone="danger">Expired</Badge>}>
            <span>
              {left()} ·{" "}
              {new Date(expiresAt()).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })}
            </span>
          </Show>
        </Row>

        <Show when={!left()}>
          <Alert tone="warning" title="This code has expired">
            Run <code>0 login</code> again in your terminal for a new one.
          </Alert>
        </Show>
        <Show when={left() && !allowed()}>
          <Alert tone="warning" title="Your role can't approve this">
            Approving needs access to projects in {team()?.name ?? "this team"}. Switch teams, or
            ask a team admin.
          </Alert>
        </Show>
        <Show when={error()}>
          <Alert tone="danger">{error()}</Alert>
        </Show>

        <div class="flex justify-end gap-3">
          <Button
            variant="secondary"
            loading={busy() === "deny"}
            disabled={busy() !== null || !left()}
            onClick={() => void decide(false)}
          >
            Deny
          </Button>
          <Button
            loading={busy() === "approve"}
            disabled={busy() !== null || !left() || !allowed() || approved().length === 0}
            onClick={() => void decide(true)}
          >
            Approve
          </Button>
        </div>
      </CardContent>
    </Card>
  );
}

function Row(props: { label: string; children: JSX.Element }) {
  return (
    <div class="flex items-center justify-between gap-4 border-b border-border pb-4 text-sm">
      <span class="text-muted-foreground">{props.label}</span>
      {props.children}
    </div>
  );
}

function Done(props: { outcome: "approved" | "denied"; team: string }) {
  return (
    <Show
      when={props.outcome === "approved"}
      fallback={
        <EmptyState
          icon={<CircleX class="h-5 w-5" />}
          title="Login denied"
          description="The CLI got nothing. You can return to your terminal."
        />
      }
    >
      <EmptyState
        icon={<CircleCheck class="h-5 w-5 text-emerald-600 dark:text-emerald-400" />}
        title="CLI login approved"
        description={`The CLI is signed in to ${props.team}. You can return to your terminal.`}
      />
    </Show>
  );
}

function AlreadyDecided(props: { status: DeviceRequest["status"]; onOtherCode: () => void }) {
  const view = () =>
    props.status === "denied"
      ? { title: "This login was denied", description: "Run 0 login again to start over." }
      : props.status === "consumed"
        ? {
            title: "This code was already used",
            description: "The CLI is signed in. You can return to your terminal.",
          }
        : {
            title: "This login is already approved",
            description: "You can return to your terminal.",
          };
  return (
    <EmptyState
      icon={<SquareTerminal class="h-5 w-5" />}
      title={view().title}
      description={view().description}
      action={
        <Button variant="secondary" onClick={() => props.onOtherCode()}>
          Enter another code
        </Button>
      }
    />
  );
}
