import { A, ApiProblem, api, can, useNavigate, useParams } from "@ever-one/plugin-sdk";
import {
  Alert,
  Avatar,
  Badge,
  Button,
  EmptyState,
  PageHeader,
  Spinner,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import SquareTerminal from "lucide-solid/icons/square-terminal";
import {
  createEffect,
  createMemo,
  createResource,
  createSignal,
  For,
  lazy,
  on,
  Show,
  Suspense,
} from "solid-js";
import { type ConsoleLog, endedBecause } from "../log-frame";
import type { SessionControls, Viewer } from "../terminal";
import {
  EMPTY,
  type PrimitiveState,
  reduce,
  refused,
  seed,
  type V2State,
  validProfile,
} from "../v2";
import V2Panel from "../v2-panel";

const LiveTerminal = lazy(() => import("../terminal"));

interface Session {
  id: string;
  project_slug: string;
  runner: string;
  state: "starting" | "running" | "ended";
  /** The job is up and on the relay (055 `ready`, R102): until then typing is refused. */
  ready: boolean;
  ended_reason: string | null;
  /** Why the platform ended it (the `ended` event's `why`, R60); null when the program did. */
  ended_detail: string | null;
  created_at: string;
}

function message(error: unknown): string {
  return error instanceof ApiProblem ? error.detail || error.message : String(error);
}

/** Why a console could not open (R63, R68): each is shown as its own state, not a toast. */
type Blocked = { kind: "paused" | "refused" | "unreachable"; detail: string };

export function blockedBy(error: unknown): Blocked {
  if (error instanceof ApiProblem && error.status === 403) {
    const detail = error.detail || error.message;
    return detail.startsWith("paused:")
      ? { kind: "paused", detail: detail.slice("paused:".length).trim() }
      : { kind: "refused", detail };
  }
  if (error instanceof ApiProblem && (error.status === 404 || error.status === 400)) {
    return { kind: "refused", detail: error.detail || error.message };
  }
  return { kind: "unreachable", detail: message(error) };
}

/** The relay's state, as the five states of R63 name it. */
export function stateLabel(state: string, unreachable: boolean): string {
  if (unreachable) return "cannot connect";
  if (state === "running") return "attached";
  if (state === "waiting") return "starting";
  return state;
}

/** `/console/:project` — the project's sessions and the terminal. */
export default function ProjectConsole() {
  const params = useParams<{ projectId: string }>();
  const navigate = useNavigate();
  const project = () => params.projectId;
  const [sessions, { refetch }] = createResource(project, (slug) =>
    api.get<Session[]>(`/v1/console/sessions?project=${encodeURIComponent(slug)}`),
  );
  const [active, setActive] = createSignal<string | null>(null);
  const [state, setState] = createSignal("waiting");
  const [writable, setWritable] = createSignal(false);
  const [viewers, setViewers] = createSignal<Viewer[]>([]);
  const [busy, setBusy] = createSignal(false);
  const [blocked, setBlocked] = createSignal<Blocked | null>(null);
  const [unreachable, setUnreachable] = createSignal(false);
  const [pushBack, setPushBack] = createSignal<{
    ok: boolean;
    result?: string;
    /** `save` (mid-session, R64) or `push-back` (at the end). */
    entry: string;
  } | null>(null);
  /** The runner could not check out the repository (R60 `checkout`, R63's actionable state). */
  const [checkoutFailed, setCheckoutFailed] = createSignal(false);
  /** Why the platform ended the session (R60 `ended`). */
  const [endedWhy, setEndedWhy] = createSignal<string | null>(null);
  const [controls, setControls] = createSignal<SessionControls | null>(null);
  // Console v2 (spec 008): what the runner reported, and the profile a new session starts with.
  const [v2, setV2] = createSignal<V2State>(EMPTY);
  const [lastRefusal, setLastRefusal] = createSignal<{ id: string | null; message: string } | null>(
    null,
  );
  const [profile, setProfile] = createSignal("");
  const [saving, setSaving] = createSignal(false);
  let savingTimer: number | undefined;
  const stopSaving = () => {
    if (savingTimer !== undefined) window.clearTimeout(savingTimer);
    savingTimer = undefined;
    setSaving(false);
  };

  // Another project's page must not keep showing (or ending) this one's session.
  createEffect(
    on(
      project,
      () => {
        setActive(null);
        setState("waiting");
        setViewers([]);
        setBlocked(null);
        setUnreachable(false);
        setPushBack(null);
        setCheckoutFailed(false);
        setEndedWhy(null);
      },
      { defer: true },
    ),
  );

  const live = () => (sessions() ?? []).filter((s) => s.state !== "ended");
  const current = createMemo(() => active() ?? live()[0]?.id ?? null);
  // The relay's `ended` event, or (after a reload, or an end on another replica) the session's own.
  const whyEnded = createMemo(
    () => endedWhy() ?? (sessions() ?? []).find((s) => s.id === current())?.ended_detail ?? null,
  );

  /** A `log` frame's job event (R60); log lines are the terminal's alone. */
  const onLog = (log: ConsoleLog) => {
    if (log.kind !== "event") return;
    const { name, data } = log;
    if (name === "checkout") {
      setCheckoutFailed(data.ok === false);
      return;
    }
    if (name === "ended") {
      setEndedWhy(typeof data.why === "string" ? data.why : null);
      return;
    }
    if (name === "save") stopSaving();
    if ((name !== "push-back" && name !== "save") || data.result === "disabled") return;
    setPushBack({
      ok: data.ok === true,
      result: typeof data.result === "string" ? data.result : undefined,
      entry: name,
    });
  };

  // Another session: nothing of the previous one's state carries over. Then (R66) the session's
  // saved primitives (profile, checkpoints, workers) fill in what the relay has not replayed
  // (after a restart, say); live reports win.
  createEffect(
    on(current, (id) => {
      setPushBack(null);
      setCheckoutFailed(false);
      setEndedWhy(null);
      setUnreachable(false);
      setV2(EMPTY);
      setLastRefusal(null);
      if (!id) return;
      api
        .get<PrimitiveState>(`/v1/console/sessions/${encodeURIComponent(id)}/state`)
        .then((saved) => {
          if (current() === id) setV2((s) => seed(s, saved));
        })
        .catch(() => {});
    }),
  );

  const start = async () => {
    setBusy(true);
    setBlocked(null);
    try {
      const name = profile().trim();
      const s = await api.post<Session>("/v1/console/sessions", {
        project: project(),
        ...(name ? { profile: name } : {}),
      });
      setActive(s.id);
      refetch();
    } catch (e) {
      setBlocked(blockedBy(e));
    } finally {
      setBusy(false);
    }
  };

  const end = async () => {
    const id = current();
    if (!id) return;
    try {
      await api.delete(`/v1/console/sessions/${id}`);
      // Stay on it once it leaves the live list, so the page can still say why it ended.
      setActive(id);
      refetch();
    } catch (e) {
      toast("Could not end the session", { description: message(e), tone: "danger" });
    }
  };

  return (
    <>
      <PageHeader
        title={`Console · ${project()}`}
        description="Leave and come back any time: the session keeps running and the screen is replayed."
        icon={<SquareTerminal class="h-4 w-4" />}
        actions={
          <>
            <div class="flex -space-x-2">
              <For each={viewers()}>
                {(v) => (
                  <Avatar
                    name={v.name}
                    src={v.avatar_url}
                    size={26}
                    class="ring-2 ring-background"
                  />
                )}
              </For>
            </div>
            <Show when={current() && state() !== "ended" && can("console:write")}>
              <Button variant="secondary" size="sm" onClick={() => void end()}>
                End session
              </Button>
            </Show>
            <Show when={can("console:create")}>
              <label for="console-profile" class="sr-only">
                Profile for a new session (optional)
              </label>
              <span id="console-profile-hint" class="sr-only">
                Lowercase letters, digits and dashes; applies to the new session only.
              </span>
              <input
                id="console-profile"
                class="h-8 w-28 rounded-md border border-border bg-background px-2 text-xs"
                placeholder="profile"
                title="Profile: lowercase letters, digits and dashes"
                aria-describedby="console-profile-hint"
                value={profile()}
                aria-invalid={profile() !== "" && !validProfile(profile())}
                onInput={(e) => setProfile(e.currentTarget.value.trim())}
              />
              <Button
                size="sm"
                loading={busy()}
                disabled={profile() !== "" && !validProfile(profile())}
                onClick={() => void start()}
              >
                New session
              </Button>
            </Show>
          </>
        }
      />
      <Show when={blocked()}>
        {(b) => (
          <Alert
            tone={b().kind === "paused" ? "warning" : "danger"}
            title={
              b().kind === "paused"
                ? "Paused: new sessions cannot start"
                : b().kind === "refused"
                  ? "Not allowed to open a console here"
                  : "Cannot connect to the console service"
            }
            class="mb-4"
          >
            {b().detail}
            <Show when={b().kind === "unreachable"}>
              {" "}
              <button type="button" class="underline" onClick={() => void start()}>
                Try again
              </button>
            </Show>
          </Alert>
        )}
      </Show>
      <Show when={pushBack()}>
        {(p) => (
          <Alert tone={p().ok ? "success" : "danger"} class="mb-4">
            {p().ok
              ? p().result === "nothing-to-commit"
                ? "Nothing new to push back: the repository already has every content and .ever/ change."
                : p().entry === "save"
                  ? "Saved: your content and .ever/ changes are in the repository. The session keeps running."
                  : "Your content and .ever/ changes were pushed to the repository."
              : "Your changes could not be pushed to the repository. Nothing was force-pushed; run 0 locally to recover them, or try again."}
          </Alert>
        )}
      </Show>
      <Show when={checkoutFailed()}>
        <Alert tone="danger" title="Could not check out the repository" class="mb-4">
          This session started in an empty folder, so nothing it changes can be pushed back. Your
          Git access may have expired or no longer reach this repository: reconnect Git, then open a
          new session.{" "}
          <A href="/settings/registry" class="underline">
            Reconnect Git
          </A>
        </Alert>
      </Show>
      <Show when={state() === "ended" && whyEnded()}>
        {(why) => (
          <Alert tone="info" class="mb-4">
            This session ended because {endedBecause(why())}.
          </Alert>
        )}
      </Show>
      <Show
        when={!sessions.error}
        fallback={<Alert tone="danger">{message(sessions.error)}</Alert>}
      >
        <Show
          when={current()}
          keyed
          fallback={
            <EmptyState
              title="No console running"
              description="Start one to run the 0 agent in this project's repository."
              icon={<SquareTerminal class="h-5 w-5" />}
              action={
                <Show when={can("console:create")}>
                  <Button loading={busy()} onClick={() => void start()}>
                    Open console
                  </Button>
                </Show>
              }
            />
          }
        >
          {(id: string) => (
            <>
              <div class="mb-3 flex items-center gap-2 text-xs text-muted-foreground">
                <Badge
                  tone={
                    unreachable()
                      ? "danger"
                      : state() === "running"
                        ? "success"
                        : state() === "ended"
                          ? "neutral"
                          : "info"
                  }
                >
                  {stateLabel(state(), unreachable())}
                </Badge>
                <Show when={!writable() && state() !== "ended"}>
                  <span>read-only: your role can watch, not type</span>
                </Show>
                <Show when={writable() && state() === "running" && controls()}>
                  {(c) => (
                    <Button
                      size="sm"
                      variant="secondary"
                      class="ml-auto"
                      loading={saving()}
                      title="Push content/ and .ever/ changes to the repository now"
                      onClick={() => {
                        setSaving(true);
                        c().save();
                        // A runner that never answers (an older agent, a dropped frame) does not
                        // leave the button spinning.
                        if (savingTimer !== undefined) window.clearTimeout(savingTimer);
                        savingTimer = window.setTimeout(stopSaving, 60_000);
                      }}
                    >
                      Save to repository
                    </Button>
                  )}
                </Show>
              </div>
              <div class="grid gap-4 lg:grid-cols-[minmax(0,1fr)_18rem]">
                <div class="h-[60vh]">
                  <Suspense fallback={<Spinner />}>
                    <LiveTerminal
                      sessionId={id}
                      onControl={(message) => setV2((s) => reduce(s, message))}
                      onRefused={(refusedId, message) => {
                        setV2((s) => refused(s, id, message));
                        setLastRefusal({ id: refusedId, message });
                      }}
                      onState={(s, w) => {
                        setState(s);
                        if (w !== undefined) setWritable(w);
                      }}
                      onPresence={setViewers}
                      onUnreachable={setUnreachable}
                      onControls={setControls}
                      onLog={onLog}
                      onExit={() => {
                        stopSaving();
                        setState("ended");
                        // A page opened on a live session shows the first live one; once this
                        // one ends that would be another (or none), losing why it ended (R60).
                        setActive(id);
                        refetch();
                      }}
                    />
                  </Suspense>
                </div>
                <V2Panel
                  refused={lastRefusal()}
                  state={v2()}
                  writable={writable() && state() === "running"}
                  controls={controls()}
                />
              </div>
            </>
          )}
        </Show>
        <Show when={(sessions() ?? []).length > 0}>
          <h2 class="mt-8 mb-3 text-sm font-semibold">Recent sessions</h2>
          <Table>
            <THead>
              <tr>
                <Th>Started</Th>
                <Th>Runner</Th>
                <Th>State</Th>
                <Th align="right">
                  <span class="sr-only">Actions</span>
                </Th>
              </tr>
            </THead>
            <tbody>
              <For each={sessions()}>
                {(s) => (
                  <Tr>
                    <Td class="text-muted-foreground">{new Date(s.created_at).toLocaleString()}</Td>
                    <Td>{s.runner}</Td>
                    <Td>
                      <span
                        title={
                          s.ended_detail
                            ? `Ended because ${endedBecause(s.ended_detail)}`
                            : undefined
                        }
                      >
                        <Badge tone={s.state === "ended" ? "neutral" : "success"}>
                          {s.state === "ended" ? (s.ended_reason ?? "ended") : s.state}
                        </Badge>
                      </span>
                    </Td>
                    <Td align="right">
                      <Button size="sm" variant="ghost" onClick={() => setActive(s.id)}>
                        {s.state === "ended" ? "Replay" : "Attach"}
                      </Button>
                    </Td>
                  </Tr>
                )}
              </For>
            </tbody>
          </Table>
        </Show>
      </Show>
      <p class="mt-6 text-xs text-muted-foreground">
        Or locally: <code>0</code> in a clone of the repository.{" "}
        <button type="button" class="underline" onClick={() => navigate(`/projects/${project()}`)}>
          Back to the project
        </button>
      </p>
    </>
  );
}
