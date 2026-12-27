/**
 * Screen 3, the plan review (spec 083 plan §8): every operation (`PlanPreview`), what it will not
 * do, the findings by level, each blocker's fix one click away. "Deploy" is disabled while a
 * blocker stands, and says before the person confirms when the plan deploys nothing.
 *
 * Each reading of the plan has a random idempotency key of its own: a double click or a re-send
 * of an unanswered create is the same attempt and makes one flow; a new reading is a new attempt.
 * What the screen shows because of an answer (a banner, the re-send) belongs to the reading it was
 * answered under and the next reading clears it.
 */
import { A, idempotencyKey, problemMessage } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Card,
  CardContent,
  CardHeader,
  CardTitle,
  CopyAsCli,
  Loading,
  PlanPreview,
  ProblemState,
  StatusChip,
} from "@ever-one/ui";
import { createResource, createSignal, For, onCleanup, Show, untrack } from "solid-js";
import { deployFlow, kindOf, statusOf } from "./api";
import { record } from "./flow";
import {
  cliCommand,
  DETECT_FIELDS,
  type Detected,
  deploysNothing,
  detectedOfFlow,
  type Finding,
  fixPlace,
  type Plan,
  planInput,
  planOf,
  planRows,
  type Settings,
  sameChoices,
  skippedWords,
} from "./model";

/** What the screen says because of an answer, and the reading it belongs to. */
interface Said {
  reading: number;
  tone: "info" | "warning" | "danger";
  text: string;
  /**
   * A link to the flow after the text, and the words after it. It is kept as data and drawn by
   * the screen, because a link made in an answer's handler (after an `await`) is outside the
   * router and cannot be drawn.
   */
  flowLink?: { label: string; after?: string };
  /** The create was not answered: the same attempt may be sent again. */
  resend?: boolean;
}

const LEVELS = [
  { level: "blocker", title: "Blockers", tone: "danger" },
  { level: "warning", title: "Warnings", tone: "warning" },
  { level: "info", title: "Notes", tone: "info" },
] as const;

export function ReviewStep(props: {
  detected: Detected;
  settings: Settings;
  fixedProject?: string;
  /** The values typed for the variables given here, by name (sent only in the create). */
  values: () => Record<string, string>;
  /** Back to the settings, at the part a finding's fix is made in. */
  onChange: (part: string | null) => void;
  onCreated: (flow: string) => void;
  /** The session ended: what was typed is dropped. */
  onSignedOut: () => void;
  /** The flow's detection, read again after a plan that detected again. */
  onDetected: (detected: Detected) => void;
}) {
  const input = () => planInput(props.detected, props.settings, props.fixedProject);
  const [reading, setReading] = createSignal(0);
  // The plan as last read: a reading that fails leaves it on screen, said.
  const [shown, setShown] = createSignal<Plan | null>(null);
  let key = "";
  // A reading that ends after the person left this step changes nothing: the page may hold another
  // repository's detection by then.
  let here = true;
  onCleanup(() => {
    here = false;
  });
  const [plan, { refetch }] = createResource(async (): Promise<Plan> => {
    try {
      let sent = untrack(input);
      let read = planOf(await deployFlow.plan(sent));
      // A plan that changed the branch, the directory, the port or the target detected again, and
      // recorded that detection on the flow: the settings read it, so a monorepo's directory picked
      // brings its variables, commands, port and database. The choices then made for the new
      // detection may differ (a variable it no longer names, one it brings): the plan is read once
      // more with them, so the plan shown is the one Deploy sends.
      if (DETECT_FIELDS.some((field) => Object.hasOwn(sent, field))) {
        const flow = read.flow || untrack(() => props.detected.flow);
        const view = await deployFlow.get(flow);
        // Gone: the page may hold another repository by now, so nothing is put on it.
        if (!here) return read;
        // Another flow's answer is never this detection: the plan read is still shown.
        if (flow === untrack(() => props.detected.flow)) {
          props.onDetected(detectedOfFlow(view));
          const now = untrack(input);
          if (!sameChoices(now, sent)) {
            sent = now;
            read = planOf(await deployFlow.plan(sent));
          }
        }
      }
      key = idempotencyKey();
      setShown(read);
      setReading((n) => n + 1);
      return read;
    } catch (error) {
      // The session ended while the plan was read: what was typed goes too.
      if (statusOf(error) === 401) props.onSignedOut();
      throw error;
    }
  });
  const [said, setSaid] = createSignal<Said | null>(null);
  const banner = () => {
    const s = said();
    return s && s.reading === reading() ? s : null;
  };
  // A refusal that changes the plan is said on the plan read after it.
  const readAgain = (tone: Said["tone"], text: string) => {
    const next = untrack(reading) + 1;
    setSaid({ reading: next, tone, text });
    refetch();
  };
  const [sending, setSending] = createSignal(false);
  /**
   * The variables the plan gives a value typed here that has none: dropped since (the session
   * ended), or brought by a detection read again (a directory picked). Deploy waits for them, said,
   * and never sends one as missing.
   */
  const untyped = () => {
    const values = props.values();
    const variables = record(input().variables);
    // An own property only: a variable named `constructor` is no value.
    return Object.keys(variables).filter(
      (n) => variables[n] === "given" && !Object.hasOwn(values, n),
    );
  };
  const deploy = async () => {
    const p = shown();
    if (!p || p.blocked || sending() || plan.loading || untyped().length > 0) return;
    const at = untrack(reading);
    const values = props.values();
    const body: Record<string, unknown> = { ...input(), plan_hash: p.hash };
    if (Object.keys(values).length > 0) body.values = values;
    setSending(true);
    try {
      const created = await deployFlow.create(body, key);
      props.onCreated(created.flow);
    } catch (error) {
      const kind = kindOf(error);
      const status = statusOf(error);
      if (kind === "plan-changed") {
        readAgain(
          "warning",
          "The plan changed since you read it: review it again. Nothing was created.",
        );
      } else if (kind === "plan-blocked") {
        readAgain("danger", "A blocker stands now: nothing was created. Its fix is below.");
      } else if (status === 401) {
        props.onSignedOut();
        setSaid({
          reading: at,
          tone: "danger",
          text: "Your session ended: nothing was created, and the values you typed were dropped. Sign in, then start again.",
        });
      } else if (status === 403) {
        setSaid({
          reading: at,
          tone: "danger",
          text: "Creating takes the permission deploy-flow:create (the action deploy-flow.create). Ask a team admin for it. Nothing was created.",
        });
      } else if (kind === "flow-state") {
        setSaid({
          reading: at,
          tone: "info",
          text: "This flow was created already.",
          flowLink: { label: "Follow it" },
        });
      } else if (kind === "idempotency-mismatch") {
        key = idempotencyKey();
        setSaid({
          reading: at,
          tone: "danger",
          text: "This attempt's key answered another request: nothing was created. Deploy again to send a new attempt.",
        });
      } else if (kind === "host-unavailable") {
        // The create plans again first, and the Git host did not answer that reading, so nothing
        // was created (a 503 that answered, unlike an unanswered one). Like every other refusal,
        // the next attempt has a key of its own.
        key = idempotencyKey();
        setSaid({
          reading: at,
          tone: "warning",
          text: "The Git host did not answer when the plan was checked again: nothing was created. Deploy again in a moment.",
        });
      } else if (status === 429) {
        key = idempotencyKey();
        setSaid({
          reading: at,
          tone: "warning",
          text: "Too many repositories read or planned this minute: nothing was created. Deploy again in a minute.",
        });
      } else if (status === null || status >= 500) {
        // Not answered: the same attempt (the same key) may be sent again and makes one flow.
        setSaid({
          reading: at,
          tone: "warning",
          resend: true,
          text: "The create was not answered: the flow may have been created.",
          flowLink: {
            label: "Look at the flow",
            after: ", or send it again: it is the same attempt, so it makes one flow.",
          },
        });
      } else {
        key = idempotencyKey();
        setSaid({ reading: at, tone: "danger", text: problemMessage(error) });
      }
    } finally {
      setSending(false);
    }
  };
  const cli = () => cliCommand(props.detected, props.settings, props.fixedProject);

  const unread = (error: unknown) =>
    statusOf(error) === 401
      ? "Your session ended: sign in again, then start again."
      : statusOf(error) === 403
        ? "Planning takes the permission deploy-flow:read (the action deploy-flow.plan). Ask a team admin for it."
        : null;

  return (
    <Show
      when={shown()}
      fallback={
        <Show when={plan.error} fallback={<Loading />}>
          {(error) => (
            <Show
              when={unread(error())}
              fallback={
                <ProblemState
                  error={error()}
                  subject="the plan"
                  onRetry={refetch}
                  notFound={{
                    title: "The flow is gone",
                    description: "Start again from the repository.",
                  }}
                />
              }
            >
              {(text) => <Alert tone="danger">{text()}</Alert>}
            </Show>
          )}
        </Show>
      }
    >
      {(p) => (
        <div class="space-y-4">
          <Show when={plan.error}>
            {(error) => (
              <Alert tone="warning" title="The plan was not read again">
                {unread(error()) ?? problemMessage(error())} What is shown is the last plan read;
                Deploy waits for a plan read now.
              </Alert>
            )}
          </Show>
          <Show when={banner()}>
            {(s) => (
              <Alert tone={s().tone}>
                {s().text}
                <Show when={s().flowLink}>
                  {(link) => (
                    <>
                      {" "}
                      <A
                        href={`/deploy/flows/${encodeURIComponent(p().flow)}`}
                        class="font-medium underline"
                      >
                        {link().label}
                      </A>
                      {link().after ?? ""}
                    </>
                  )}
                </Show>
              </Alert>
            )}
          </Show>
          <Show when={untyped().length > 0}>
            <Alert tone="warning">
              <span class="flex flex-wrap items-center gap-x-3 gap-y-2">
                <span class="min-w-0 flex-1 break-words">
                  No value for {untyped().join(", ")}: type it in the settings. Deploy waits for it,
                  and nothing is created without it.
                </span>
                <Button size="sm" variant="secondary" onClick={() => props.onChange("variables")}>
                  Change it<span class="sr-only"> for {untyped().join(", ")}</span>
                </Button>
              </span>
            </Alert>
          </Show>
          <Card>
            <CardHeader>
              <CardTitle>What it will do</CardTitle>
            </CardHeader>
            <CardContent>
              <PlanPreview rows={planRows(p())} caption="The deploy's plan" showUnchanged />
            </CardContent>
          </Card>
          <Card>
            <CardHeader>
              <CardTitle>What it will not do</CardTitle>
            </CardHeader>
            <CardContent>
              <ul aria-label="Will not do" class="list-disc space-y-1 pl-5 text-sm">
                <For each={p().skipped}>
                  {(s) => <li class="break-words">{skippedWords(s)}</li>}
                </For>
                <For each={p().notDone}>
                  {(n) => <li>{n.charAt(0).toUpperCase() + n.slice(1)}</li>}
                </For>
              </ul>
            </CardContent>
          </Card>
          <For each={LEVELS}>
            {(l) => (
              <Findings
                title={l.title}
                tone={l.tone}
                findings={p().findings.filter((f) => f.level === l.level)}
                onChange={props.onChange}
              />
            )}
          </For>
          <Show when={deploysNothing(p())}>
            {(why) => (
              <Alert tone="warning" title="This plan deploys nothing">
                It makes what is listed above, and nothing runs: {why()}.
              </Alert>
            )}
          </Show>
          <div class="flex flex-wrap items-center gap-3">
            <Button variant="secondary" onClick={() => props.onChange(null)}>
              Change settings
            </Button>
            <Button
              disabled={p().blocked || plan.loading || Boolean(plan.error) || untyped().length > 0}
              loading={sending()}
              onClick={() => void deploy()}
            >
              {banner()?.resend
                ? "Send again"
                : deploysNothing(p())
                  ? "Create, deploy nothing"
                  : "Deploy"}
            </Button>
            <Show when={p().blocked}>
              <span class="text-sm text-destructive">A blocker stands: fix it first.</span>
            </Show>
          </div>
          <CopyAsCli command={cli().command} />
          <For each={cli().notes}>{(n) => <p class="text-xs text-muted-foreground">{n}</p>}</For>
        </div>
      )}
    </Show>
  );
}

/** What a finding is about, as its control's name says it: its code, and its subject. */
const about = (f: Finding) => (f.subject ? `${f.code} (${f.subject})` : f.code);

function Findings(props: {
  title: string;
  tone: "danger" | "warning" | "info";
  findings: Finding[];
  onChange: (part: string | null) => void;
}) {
  return (
    <Show when={props.findings.length > 0}>
      <Card>
        <CardHeader>
          <CardTitle>{props.title}</CardTitle>
        </CardHeader>
        <CardContent>
          <ul aria-label={props.title} class="space-y-2 text-sm">
            <For each={props.findings}>
              {(f) => {
                const place = fixPlace(f);
                return (
                  <li data-finding={f.code} class="flex flex-wrap items-start gap-x-3 gap-y-1">
                    <StatusChip tone={props.tone} label={f.code} />
                    <span class="min-w-0 flex-1 break-words">
                      <Show when={f.subject}>
                        <code class="font-mono">{f.subject}</code>:{" "}
                      </Show>
                      {f.fix}
                    </span>
                    <Show when={place && "section" in place ? place.section : null}>
                      {(part) => (
                        <Button
                          size="sm"
                          variant="secondary"
                          onClick={() => props.onChange(part())}
                        >
                          {/* Each button names its finding, after the words it shows. */}
                          Change it<span class="sr-only"> for {about(f)}</span>
                        </Button>
                      )}
                    </Show>
                    <Show when={place && "href" in place ? place.href : null}>
                      {(href) => (
                        <A href={href()} class="text-primary underline-offset-4 hover:underline">
                          Connect a Git host<span class="sr-only"> for {about(f)}</span>
                        </A>
                      )}
                    </Show>
                  </li>
                );
              }}
            </For>
          </ul>
        </CardContent>
      </Card>
    </Show>
  );
}
