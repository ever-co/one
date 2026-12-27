/**
 * `/deploy/flows/:id`: one deploy flow, followed (spec 083 plan §8, screen 4; H62). Its steps live
 * on the workspace's `deploy-flow` topic, read again on every event, and once each time the stream
 * turns live (a stream that opens replays nothing). While the stream is not live and the flow runs,
 * the page reads every 5 s instead; a refusal to read (401, 403) stops that. It ends with the
 * address, or with what was not deployed and why, or with what failed and the way on (the
 * diagnosis's `next`).
 *
 * What the page keeps because of an answer belongs to the flow and the reading it was made under:
 * an accepted retry's banner lasts until the next reading; a refused or unanswered retry reads the
 * flow again and is said with that reading (one not failed any more says so), until the next.
 */
import {
  A,
  ApiProblem,
  liveStatus,
  me,
  problemMessage,
  useLiveQuery,
  useParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  buttonVariants,
  Card,
  CardContent,
  CardHeader,
  CardTitle,
  docsHref,
  EmptyState,
  Loading,
  PageHeader,
  ProblemState,
  StatusChip,
} from "@ever-one/ui";
import Lock from "lucide-solid/icons/lock";
import LogIn from "lucide-solid/icons/log-in";
import Rocket from "lucide-solid/icons/rocket";
import {
  createEffect,
  createMemo,
  createSignal,
  For,
  Match,
  on,
  onCleanup,
  Show,
  Switch,
  untrack,
} from "solid-js";
import { deployFlow, statusOf, valuesNeeded } from "../api";
import {
  type Chip,
  type Diagnosis,
  type Ending,
  ended,
  endingOf,
  type FlowView,
  flowChip,
  madeWords,
  moving,
  nextStep,
  opWords,
  stepChip,
  stepsOf,
  subjectOf,
  type Taken,
  type TakenBack,
  takenShare,
} from "../flow";

/** The poll while the stream is not live (plan §8: "a 5 s poll fallback"). */
export const POLL_MS = 5_000;
const DOCS = "platform/deploy-from-git";

function ChipOf(props: { chip: Chip; class?: string }) {
  const known = () => ("domain" in props.chip ? props.chip : null);
  const own = () => ("tone" in props.chip ? props.chip : null);
  return (
    <StatusChip
      class={props.class}
      domain={known()?.domain}
      state={known()?.state}
      tone={own()?.tone}
      label={own()?.label}
      icon={own()?.icon}
    />
  );
}

/** A banner the page shows because of an answer: its words, and a docs link after them. */
interface Banner {
  tone: "info" | "warning" | "danger";
  text: string;
  docs?: { label: string; page: string };
}

/** A retry's answer: `error` is `null` when it was accepted, else the refusal or the lost request. */
interface Answered {
  flow: string;
  /** The reading it was answered under. */
  at: number;
  error: unknown;
}

export default function FollowPage() {
  const params = useParams<{ id: string }>();
  const topics = () => {
    const workspace = me()?.workspace.id;
    return workspace ? [`deploy-flow:${workspace}`] : [];
  };
  const [flow, { refetch }] = useLiveQuery(() => deployFlow.get(params.id), topics);

  // The last good reading of this flow, kept on screen when reading it again fails; how many
  // readings of it there were; a retry's answer. All of it is the flow's own: another flow's page
  // starts from nothing.
  const [last, setLast] = createSignal<FlowView | null>(null);
  const [reading, setReading] = createSignal(0);
  const [answered, setAnswered] = createSignal<Answered | null>(null);
  /** The flow whose retry is being sent. */
  const [retrying, setRetrying] = createSignal<string | null>(null);
  createEffect(
    on(
      () => params.id,
      () => {
        setLast(null);
        setReading(0);
        setAnswered(null);
      },
    ),
  );
  createEffect(() => {
    if (flow.error || flow.loading) return;
    const now = flow();
    if (now && now.id === params.id) {
      setLast(now);
      setReading((n) => n + 1);
    }
  });
  /** Reading the flow was refused: the session ended or the permission went. */
  const refused = () => {
    const status = statusOf(flow.error);
    return status === 401 || status === 403;
  };

  // A stream that opens replays nothing, so each time it turns live the flow is read once: one that
  // ended before the stream opened is seen to end.
  createEffect(
    on(
      liveStatus,
      (now, before) => {
        if (now !== "live" || before === "live" || untrack(topics).length === 0) return;
        const shown = untrack(last);
        if (shown ? ended(shown.status) : untrack(() => flow.error) !== undefined) return;
        if (untrack(refused)) return;
        refetch();
      },
      { defer: true },
    ),
  );

  // The fallback: while the stream is not live (or not yet asked for), read every 5 s while the
  // flow runs. A flow never read has its own state and its "Try again"; a refusal stops it.
  const polling = createMemo(() => {
    const shown = last();
    return (
      shown !== null &&
      moving(shown.status) &&
      !refused() &&
      !(liveStatus() === "live" && topics().length > 0)
    );
  });
  createEffect(() => {
    if (!polling()) return;
    const timer = setInterval(() => refetch(), POLL_MS);
    onCleanup(() => clearInterval(timer));
  });

  // An accepted retry is said until the next reading. A refused or unanswered one reads the flow
  // again and is said with that reading, until the one after; when the reading again fails, it is
  // said from its answer alone.
  const banner = (): Banner | null => {
    const a = answered();
    if (!a || a.flow !== params.id) return null;
    if (a.error === null) {
      return a.at === reading()
        ? { tone: "info", text: "Retrying: the steps below follow it." }
        : null;
    }
    if (reading() === a.at + 1) return retryWords(a.error, last());
    if (reading() === a.at && flow.error !== undefined && !flow.loading) {
      return retryWords(a.error, null);
    }
    return null;
  };
  const retry = async () => {
    const id = params.id;
    setRetrying(id);
    try {
      await deployFlow.retry(id);
      setAnswered({ flow: id, at: untrack(reading), error: null });
    } catch (error) {
      setAnswered({ flow: id, at: untrack(reading), error });
    } finally {
      setRetrying((r) => (r === id ? null : r));
    }
    // Whatever the answer, the flow is read again: the page says where it is now.
    if (untrack(() => params.id) === id) refetch();
  };

  return (
    <div class="mx-auto w-full max-w-4xl">
      <Show
        when={last()}
        fallback={
          <Show when={flow.error} fallback={<Loading />}>
            {(error) => <Unread error={error()} onRetry={refetch} />}
          </Show>
        }
      >
        {(view) => (
          <>
            <PageHeader
              title={`Deploy ${subjectOf(view())}`}
              description={`Flow ${view().id}`}
              icon={<Rocket class="h-4 w-4" />}
              docs={DOCS}
              actions={<ChipOf chip={flowChip(view().status)} />}
            />
            <p class="sr-only" aria-live="polite">
              {chipLabel(flowChip(view().status))}
            </p>
            <Show when={flow.error}>
              {(error) => (
                <Alert tone="warning" class="mb-4" title="Not read again">
                  {unreadWords(error())} What is shown is the last reading.
                </Alert>
              )}
            </Show>
            <Show when={banner()}>
              {(b) => (
                <Alert tone={b().tone} class="mb-4">
                  {b().text}
                  <Show when={b().docs}>
                    {(docs) => (
                      <>
                        {" "}
                        <a
                          href={docsHref(docs().page)}
                          target="_blank"
                          rel="noreferrer"
                          class="font-medium underline underline-offset-4"
                        >
                          {docs().label}
                          <span class="sr-only"> (opens in a new tab)</span>
                        </a>
                      </>
                    )}
                  </Show>
                </Alert>
              )}
            </Show>
            <EndingCard
              ending={endingOf(view())}
              mine={whose(view())}
              retrying={retrying() === view().id}
              onRetry={() => void retry()}
            />
            <Card class="mb-6">
              <CardHeader>
                <CardTitle>Steps</CardTitle>
              </CardHeader>
              <CardContent>
                <Show
                  when={stepsOf(view()).length > 0}
                  fallback={
                    <p class="text-sm text-muted-foreground">
                      No step has started: nothing was created by this flow.
                    </p>
                  }
                >
                  <ol aria-label="Steps" class="space-y-2">
                    <For each={stepsOf(view())}>
                      {(step) => (
                        <li
                          data-step={step.seq}
                          data-state={step.state}
                          class="flex flex-wrap items-start gap-x-3 gap-y-1 text-sm"
                        >
                          <ChipOf chip={stepChip(step.state)} class="mt-0.5" />
                          <span class="min-w-0 flex-1 break-words">
                            {opWords(step.op, step.subject)}
                            <Show when={step.error}>
                              <span class="block break-words text-destructive">{step.error}</span>
                            </Show>
                          </span>
                        </li>
                      )}
                    </For>
                  </ol>
                </Show>
              </CardContent>
            </Card>
          </>
        )}
      </Show>
    </div>
  );
}

/**
 * Whether the signed-in person started the flow (only they retry it), or `null` until the session
 * has loaded: nothing about the retry is said before it is known.
 */
function whose(view: FlowView): boolean | null {
  const account = me()?.account.id;
  return account === undefined ? null : account === view.created_by;
}

function chipLabel(chip: Chip): string {
  if ("label" in chip) return chip.label;
  return chip.state === "running" ? "Running" : chip.state.replace(/^./, (c) => c.toUpperCase());
}

/** Why the flow could not be read, in words. */
function unreadWords(error: unknown): string {
  if (statusOf(error) === 401) return "Your session ended: sign in again to follow this flow.";
  if (statusOf(error) === 403) return "You no longer have the permission deploy-flow:read.";
  return problemMessage(error);
}

/** The page when the flow was never read: a refusal named, or the problem with a retry. */
function Unread(props: { error: unknown; onRetry: () => void }) {
  return (
    <Switch
      fallback={
        <ProblemState
          error={props.error}
          subject="this deploy flow"
          onRetry={props.onRetry}
          level={1}
          notFound={{
            title: "No such deploy flow",
            description: "This team has no deploy flow with that id, or it was removed.",
          }}
        />
      }
    >
      <Match when={statusOf(props.error) === 403}>
        <EmptyState
          level={1}
          icon={<Lock class="h-5 w-5" />}
          title="You can't follow this flow"
          description="Reading a deploy flow takes the permission deploy-flow:read (the action deploy-flow.get). Ask a team admin for it."
          docs={{ page: DOCS }}
        />
      </Match>
      <Match when={statusOf(props.error) === 401}>
        <EmptyState
          level={1}
          icon={<LogIn class="h-5 w-5" />}
          title="Your session ended"
          description="Sign in again to follow this flow. It goes on without this page: nothing was stopped."
        />
      </Match>
    </Switch>
  );
}

/**
 * A refused or unanswered retry, in words: with the reading after it (`now`), or from the answer
 * alone when that reading failed.
 */
function retryWords(error: unknown, now: FlowView | null): Banner {
  // A flow not failed any more is where the page shows it now, whatever the answer: a retry of a
  // flow that is not failed is refused as a create without a plan (400), or as raced (409), and an
  // unanswered retry may have started it.
  if (now && now.status !== "failed") {
    return { tone: "info", text: "It is not failed any more: the page shows where it is now." };
  }
  const status = statusOf(error);
  if (!(error instanceof ApiProblem)) {
    return now
      ? {
          tone: "warning",
          text: "The retry was not answered, and the flow still reads failed: retry it again.",
        }
      : {
          tone: "warning",
          text: "The retry was not answered: it may have started. The steps below show it when it did.",
        };
  }
  if (status === 401) {
    return { tone: "danger", text: "Your session ended: sign in again, then retry." };
  }
  if (status === 403) {
    return {
      tone: "danger",
      text: "You can't retry this flow: a retry takes the permission deploy-flow:create (the action deploy-flow.create), and only the person who started the flow retries it.",
    };
  }
  const needed = valuesNeeded(error);
  if (needed.length > 0) {
    return {
      tone: "warning",
      text: `A retry needs ${needed.length === 1 ? "a value" : "values"} for ${needed.join(", ")} again, so nothing was retried. This page does not take values: retry with them through the API.`,
      docs: { label: "How to retry with values", page: `${DOCS}#retry-with-values` },
    };
  }
  // A 400 or a 409 is how a retry of a flow no longer failed is refused. With no reading after it,
  // the page cannot say where the flow is, and says so in its own words, never the server's.
  if (!now && (status === 400 || status === 409)) {
    return {
      tone: "warning",
      text: "The retry was refused: the flow may not be failed any more, and reading it again failed, so this page cannot say where it is. Reload the page to see.",
    };
  }
  return { tone: "danger", text: problemMessage(error) };
}

function TakenList(props: { label: string; items: Taken[] }) {
  return (
    <Show when={props.items.length > 0}>
      <div class="mt-3">
        <p class="text-xs font-medium text-muted-foreground">{props.label}</p>
        <ul aria-label={props.label} class="mt-1 space-y-1 text-sm">
          <For each={props.items}>
            {(t) => (
              <li class="break-words">
                {madeWords(t.op).replace(/^./, (c) => c.toUpperCase())}{" "}
                <code class="font-mono">{t.object}</code>
                <Show when={t.why}>
                  <span class="text-muted-foreground">: {t.why}</span>
                </Show>
              </li>
            )}
          </For>
        </ul>
      </div>
    </Show>
  );
}

/** A failed flow's title: it says what was made was taken back only as far as the lists say so. */
function failedTitle(taken: TakenBack | null): string {
  switch (taken && takenShare(taken)) {
    case "all":
      return "Failed, and what it made was taken back";
    case "part":
      return "Failed, and part of what it made was taken back";
    default:
      return "Failed";
  }
}

/** What the page says of a flow's undo: what it took back and kept, or that it took nothing back. */
function TakenBackWords(props: { taken: TakenBack | null; began: boolean; ended: string }) {
  return (
    <Show
      when={props.taken}
      fallback={
        <p class="text-muted-foreground">
          {props.began
            ? `It ${props.ended} after its deploy began, so nothing was taken back: what it made stays.`
            : "Nothing was taken back: what it made stays."}
        </p>
      }
    >
      {(taken) => (
        <>
          <p class="text-muted-foreground">
            {
              {
                all: `It ${props.ended} before its deploy began, so what it had made was taken back.`,
                part: `It ${props.ended} before its deploy began, so part of what it had made was taken back; the rest is kept, each for the reason shown.`,
                none: `It ${props.ended} before its deploy began, but nothing it made was taken back: each is kept, for the reason shown.`,
                nothing: `It ${props.ended} before its deploy began, and nothing it made had to be taken back.`,
              }[takenShare(taken())]
            }
          </p>
          <TakenList label="Taken back" items={taken().removed} />
          <TakenList label="Kept" items={taken().kept} />
        </>
      )}
    </Show>
  );
}

/** The retry, for the person who started the flow; nothing until the session says who that is. */
function RetryButton(props: { mine: boolean | null; retrying: boolean; onRetry: () => void }) {
  return (
    <Switch>
      <Match when={props.mine === true}>
        <Button loading={props.retrying} onClick={() => props.onRetry()}>
          Retry
        </Button>
      </Match>
      <Match when={props.mine === false}>
        <p class="text-sm text-muted-foreground">Only the person who started it can retry it.</p>
      </Match>
    </Switch>
  );
}

function DiagnosisCard(props: {
  diagnosis: Diagnosis;
  project: string;
  resource: string;
  mine: boolean | null;
  retrying: boolean;
  onRetry: () => void;
}) {
  const next = () => nextStep(props.diagnosis.next, props.project, props.resource);
  return (
    <Card class="mb-6 border-destructive/30" data-ending="diagnosed">
      <CardHeader>
        <CardTitle>The deploy failed</CardTitle>
      </CardHeader>
      <CardContent class="space-y-3 text-sm">
        <dl class="grid gap-x-4 gap-y-1 sm:grid-cols-[8rem_1fr]">
          <dt class="text-muted-foreground">Step</dt>
          <dd class="break-words">{opWords(props.diagnosis.step, "").trim()}</dd>
          <dt class="text-muted-foreground">Cause</dt>
          <dd class="break-words">{props.diagnosis.cause}</dd>
          <Show when={props.diagnosis.fix}>
            <dt class="text-muted-foreground">Fix</dt>
            <dd class="break-words">{props.diagnosis.fix}</dd>
          </Show>
        </dl>
        <p class="text-muted-foreground">
          What this flow made stays: a deploy that began is never taken back.
        </p>
        <div class="flex flex-wrap items-center gap-3">
          <Switch>
            <Match when={next().kind === "retry"}>
              <RetryButton mine={props.mine} retrying={props.retrying} onRetry={props.onRetry} />
            </Match>
            <Match when={next().kind === "link" && (next() as { href: string; label: string })}>
              {(link) => (
                <A href={link().href} class={buttonVariants({ variant: "default" })}>
                  {link().label}
                </A>
              )}
            </Match>
            <Match when={next().kind === "docs" && (next() as { page: string; label: string })}>
              {(docs) => (
                <a
                  href={docsHref(docs().page)}
                  target="_blank"
                  rel="noreferrer"
                  class={buttonVariants({ variant: "secondary" })}
                >
                  {docs().label}
                  <span class="sr-only"> (opens in a new tab)</span>
                </a>
              )}
            </Match>
          </Switch>
        </div>
      </CardContent>
    </Card>
  );
}

function EndingCard(props: {
  ending: Ending;
  mine: boolean | null;
  retrying: boolean;
  onRetry: () => void;
}) {
  const e = () => props.ending;
  const projectLink = (project: string) => (
    <Show when={project}>
      <A
        href={`/projects/${encodeURIComponent(project)}`}
        class={buttonVariants({ variant: "secondary" })}
      >
        Open project
      </A>
    </Show>
  );
  return (
    <Switch>
      <Match when={e().kind === "running"}>
        <Alert tone="info" class="mb-6" title="Deploying">
          The steps below change as they run.
        </Alert>
      </Match>
      <Match when={e().kind === "not_started" && (e() as Extract<Ending, { kind: "not_started" }>)}>
        {(x) => (
          <Alert tone="info" class="mb-6" title="Not created">
            This flow was {x().status} and never confirmed: nothing was created.
          </Alert>
        )}
      </Match>
      <Match when={e().kind === "unknown" && (e() as Extract<Ending, { kind: "unknown" }>)}>
        {(x) => (
          <Alert tone="info" class="mb-6" title="A status this page does not know">
            This flow's status is "{x().status}", which this page does not know. The steps below are
            as last read.
          </Alert>
        )}
      </Match>
      <Match when={e().kind === "deployed" && (e() as Extract<Ending, { kind: "deployed" }>)}>
        {(x) => (
          <Card class="mb-6 border-success/30" data-ending="deployed">
            <CardHeader>
              <CardTitle>Deployed</CardTitle>
            </CardHeader>
            <CardContent class="space-y-3 text-sm">
              <Show
                when={x().address}
                fallback={<p class="break-words">No address yet: {x().why}.</p>}
              >
                {(address) => (
                  <p class="break-all">
                    <a
                      href={address()}
                      target="_blank"
                      rel="noreferrer"
                      class="font-medium text-primary underline-offset-4 hover:underline"
                    >
                      {address()}
                      <span class="sr-only"> (opens in a new tab)</span>
                    </a>
                  </p>
                )}
              </Show>
              <Show when={x().commit}>
                <p class="text-muted-foreground">
                  Commit <code class="font-mono">{x().commit.slice(0, 12)}</code>
                </p>
              </Show>
              <div class="flex flex-wrap gap-3">{projectLink(x().project)}</div>
            </CardContent>
          </Card>
        )}
      </Match>
      <Match
        when={
          e().kind === "nothing_deployed" && (e() as Extract<Ending, { kind: "nothing_deployed" }>)
        }
      >
        {(x) => (
          <Card class="mb-6 border-warning/30" data-ending="nothing_deployed">
            <CardHeader>
              <CardTitle>Created, nothing deployed</CardTitle>
            </CardHeader>
            <CardContent class="space-y-3 text-sm">
              <p class="break-words">Nothing runs yet: {x().why}.</p>
              <div class="flex flex-wrap gap-3">{projectLink(x().project)}</div>
            </CardContent>
          </Card>
        )}
      </Match>
      <Match when={e().kind === "diagnosed" && (e() as Extract<Ending, { kind: "diagnosed" }>)}>
        {(x) => (
          <DiagnosisCard
            diagnosis={x().diagnosis}
            project={x().project}
            resource={x().resource}
            mine={props.mine}
            retrying={props.retrying}
            onRetry={props.onRetry}
          />
        )}
      </Match>
      <Match
        when={
          e().kind === "cleanup_unfinished" &&
          (e() as Extract<Ending, { kind: "cleanup_unfinished" }>)
        }
      >
        {(x) => (
          <Card class="mb-6 border-destructive/30" data-ending="cleanup_unfinished">
            <CardHeader>
              <CardTitle>Failed, and its clean-up did not finish</CardTitle>
            </CardHeader>
            <CardContent class="space-y-3 text-sm">
              <p class="break-words">
                Its clean-up did not finish: some of what it made may remain.
              </p>
              <dl class="grid gap-x-4 gap-y-1 sm:grid-cols-[8rem_1fr]">
                <dt class="text-muted-foreground">Cause</dt>
                <dd class="break-words">{x().cause}</dd>
              </dl>
              <RetryButton mine={props.mine} retrying={props.retrying} onRetry={props.onRetry} />
            </CardContent>
          </Card>
        )}
      </Match>
      <Match when={e().kind === "failed" && (e() as Extract<Ending, { kind: "failed" }>)}>
        {(x) => (
          <Card
            class="mb-6 border-destructive/30"
            data-ending={x().taken?.removed.length ? "undone" : "failed"}
          >
            <CardHeader>
              <CardTitle>{failedTitle(x().taken)}</CardTitle>
            </CardHeader>
            <CardContent class="space-y-3 text-sm">
              <Show when={x().failed}>
                {(step) => (
                  <p class="break-words">
                    {opWords(step().op, step().subject)} failed
                    <Show when={step().error}>: {step().error}</Show>
                  </p>
                )}
              </Show>
              <TakenBackWords taken={x().taken} began={x().began} ended="failed" />
              <RetryButton mine={props.mine} retrying={props.retrying} onRetry={props.onRetry} />
            </CardContent>
          </Card>
        )}
      </Match>
      <Match when={e().kind === "canceled" && (e() as Extract<Ending, { kind: "canceled" }>)}>
        {(x) => (
          <Card class="mb-6" data-ending="canceled">
            <CardHeader>
              <CardTitle>Canceled</CardTitle>
            </CardHeader>
            <CardContent class="space-y-3 text-sm">
              <TakenBackWords taken={x().taken} began={x().began} ended="was canceled" />
            </CardContent>
          </Card>
        )}
      </Match>
    </Switch>
  );
}
