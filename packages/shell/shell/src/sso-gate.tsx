import {
  ApiProblem,
  api,
  me,
  onSsoRequired,
  problemMessage,
  refreshSession,
  scopedWorkspace,
  session,
  signOut,
} from "@ever-one/plugin-sdk";
import { Button, Dialog, EmptyState, LinkButton, Loading, toast } from "@ever-one/ui";
import { useLocation } from "@solidjs/router";
import KeyRound from "lucide-solid/icons/key-round";
import {
  createEffect,
  createMemo,
  createResource,
  createSignal,
  type JSX,
  Match,
  on,
  onCleanup,
  Show,
  Switch,
} from "solid-js";
import { fallbackRequirement, gateTarget, type Requirement } from "./sso-required";

const REQUIRED = "/v1/sso-oidc/required?team=current";

/** `/required` for the active team: `null` when it requires nothing (204). */
async function loadRequirement(): Promise<Requirement | null> {
  return (await api.get<Requirement | undefined>(REQUIRED)) ?? null;
}

/**
 * The shell's answer to `sso-required` (spec 011 §1.8): when any request into the active team
 * comes back 403 `urn:ever-one:sso-required`, the page body is replaced by a way to satisfy the
 * team's sign-in requirement. A new page, or another team, asks again.
 */
export function SsoGate(props: { children: JSX.Element }) {
  const location = useLocation();
  const [method, setMethod] = createSignal<string | null>(null);
  const off = onSsoRequired((required) => setMethod(required || "unknown"));
  onCleanup(off);
  const where = createMemo(() => `${location.pathname}|${me()?.workspace.id ?? ""}`);
  createEffect(on(where, () => setMethod(null), { defer: true }));
  return (
    <Show when={method()} keyed fallback={props.children}>
      {(required) => <Gate method={required} onLifted={() => setMethod(null)} />}
    </Show>
  );
}

function Gate(props: { method: string; onLifted: () => void }) {
  const location = useLocation();
  const [requirement, { refetch }] = createResource(async () => {
    try {
      return await loadRequirement();
    } catch (error) {
      // A server without single sign-on still enforces installation-wide providers.
      if (error instanceof ApiProblem && error.status === 404) {
        return fallbackRequirement(props.method) ?? undefined;
      }
      throw error;
    }
  });
  const [lifting, setLifting] = createSignal(false);
  const here = () => location.pathname + location.search;
  const team = () => me()?.workspace.name ?? "This team";
  const owner = () => me()?.workspace.role === "owner";
  const linking = () => Boolean(session()) && !scopedWorkspace();

  const ready = () => !requirement.loading && !requirement.error;

  return (
    <Switch fallback={<Loading />}>
      <Match when={requirement.error}>
        {(error) => (
          <EmptyState
            level={1}
            icon={<KeyRound class="h-5 w-5" />}
            title={`${team()} requires single sign-on`}
            description={problemMessage(error())}
            action={
              <Button variant="secondary" onClick={() => void refetch()}>
                Try again
              </Button>
            }
          />
        )}
      </Match>
      <Match when={ready() && requirement() === null}>
        <EmptyState
          level={1}
          icon={<KeyRound class="h-5 w-5" />}
          title={`${team()} no longer requires single sign-on`}
          description="Its requirement changed while the page was open."
          action={<Button onClick={() => props.onLifted()}>Reload the page</Button>}
        />
      </Match>
      <Match when={ready() && requirement() === undefined}>
        <EmptyState
          level={1}
          icon={<KeyRound class="h-5 w-5" />}
          title={`${team()} requires single sign-on`}
          description="Sign out, then sign in through your team's identity provider."
          action={<Button onClick={() => void signOut()}>Sign out</Button>}
        />
      </Match>
      <Match when={ready() && requirement()}>
        {(r) => (
          <>
            <EmptyState
              level={1}
              icon={<KeyRound class="h-5 w-5" />}
              title={`${team()} requires ${r().label}`}
              description={
                linking()
                  ? `Continue with ${r().label} once to connect it to your account. Your other teams and your personal workspace stay as they are.`
                  : `Sign in with ${r().label} to open ${team()}.`
              }
              action={
                <div class="flex flex-wrap justify-center gap-2">
                  {/* A server route: `rel="external"` keeps the router from opening it here. */}
                  <LinkButton href={gateTarget(r(), session(), here())} rel="external">
                    <KeyRound class="h-4 w-4" />
                    Continue with {r().label}
                  </LinkButton>
                  <Show when={owner()}>
                    <Button variant="ghost" onClick={() => setLifting(true)}>
                      Turn off the requirement
                    </Button>
                  </Show>
                </div>
              }
            />
            <Show when={lifting()}>
              <LiftDialog
                requirement={r()}
                team={team()}
                onClose={() => setLifting(false)}
                onLifted={props.onLifted}
              />
            </Show>
          </>
        )}
      </Match>
    </Switch>
  );
}

/**
 * The owner's way out when the identity provider is down (D8): turning the requirement off works
 * from any session the owner has. It is audited, and every admin is told.
 */
function LiftDialog(props: {
  requirement: Requirement;
  team: string;
  onClose: () => void;
  onLifted: () => void;
}) {
  const [busy, setBusy] = createSignal(false);
  const lift = async () => {
    setBusy(true);
    try {
      if (props.requirement.kind === "workspace") {
        await api.put("/v1/sso-oidc/teams/current/enforcement", { enforced: false });
      } else {
        await api.put("/v1/teams/current/sso", { provider: null });
      }
      toast(`${props.team} no longer requires ${props.requirement.label}`, {
        description: "Every admin is told. Turn it on again from Single sign-on.",
      });
      await refreshSession();
      props.onClose();
      props.onLifted();
    } catch (error) {
      toast("Could not turn it off", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Stop requiring ${props.requirement.label}?`}
      description={`As the owner you can lift it without signing in through it, for when ${props.requirement.label} is down. Members can then act in ${props.team} with any sign-in method; every admin is told.`}
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button variant="destructive" loading={busy()} onClick={() => void lift()}>
            Turn it off
          </Button>
        </>
      }
    />
  );
}

/**
 * Shown in the header while a team's identity provider signed this session in: it reaches that
 * one team only (I4). "Use your full account" signs out, to sign in the usual way.
 */
export function ScopedChip() {
  const [requirement] = createResource(scopedWorkspace, async () => {
    try {
      return await loadRequirement();
    } catch {
      return null;
    }
  });
  const label = () => {
    const r = requirement();
    return r && r.method === session()?.method ? r.label : "single sign-on";
  };
  return (
    <div class="flex min-w-0 items-center gap-2 rounded-full border border-border bg-card py-0.5 pr-1 pl-2.5 text-xs">
      <KeyRound class="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
      <span class="truncate">
        Signed in with {label()}: {me()?.workspace.name ?? "this team"} only
      </span>
      <button
        type="button"
        class="shrink-0 rounded-full px-2 py-0.5 font-medium text-primary hover:bg-surface-secondary"
        onClick={() => void signOut()}
      >
        Use your full account
      </button>
    </div>
  );
}
