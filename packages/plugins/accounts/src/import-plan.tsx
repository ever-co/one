/**
 * An import's plan and its apply (spec 081 §7.3): what the source is, what One will create, the
 * findings (blockers first), the variables and their values, the custom domains to move, what is
 * not mapped and what One leaves undone. "Import and deploy" waits while a blocker or a variable
 * without a value is left, and says why; it is sent under one key per plan, so a double click or
 * a resend makes one import. A changed plan is read again before anything is applied.
 */
import { A, idempotencyKey } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  docsHref,
  Input,
  PlanPreview,
  StatusChip,
  Switch,
  toast,
} from "@ever-one/ui";
import { createEffect, createSignal, For, type JSX, Show } from "solid-js";
import { Dynamic } from "solid-js/web";
import { type Applied, accounts, say } from "./api";
import {
  applyBody,
  applyWaits,
  domainsToMove,
  type Finding,
  findingsByLevel,
  fixHref,
  generatedValue,
  importView,
  type Plan,
  planRows,
  reasonOf,
  sourceFacts,
  variableNeed,
} from "./model";
import { focusSoon } from "./parts";

/** A section's heading: `h2` on the import's page, `h3` in the sheet under its title. */
function Heading(props: { level: 2 | 3; children: JSX.Element }) {
  return (
    <Dynamic component={props.level === 2 ? "h2" : "h3"} class="mb-2 text-sm font-semibold">
      {props.children}
    </Dynamic>
  );
}

function Findings(props: {
  level: 2 | 3;
  title: string;
  findings: Finding[];
  tone: "danger" | "warning" | "info";
}) {
  return (
    <Show when={props.findings.length > 0}>
      <section aria-label={props.title}>
        <Heading level={props.level}>{props.title}</Heading>
        <ul class="space-y-2">
          <For each={props.findings}>
            {(f) => (
              <li data-finding={f.code}>
                <Alert tone={props.tone}>
                  <span class="font-medium">{f.subject || f.code}</span>
                  <Show when={f.fix}>: {f.fix}</Show>
                  <Show when={fixHref(f)}>
                    {(where) => (
                      <>
                        {" "}
                        <A
                          class="font-medium text-primary underline-offset-4 hover:underline"
                          href={where().href}
                        >
                          {where().label}
                        </A>
                      </>
                    )}
                  </Show>
                </Alert>
              </li>
            )}
          </For>
        </ul>
      </section>
    </Show>
  );
}

export function ImportPlan(props: {
  /** The level of its section headings (default 3: in a sheet, under the sheet's title). */
  headingLevel?: 2 | 3;
  importId: string;
  plan: Plan;
  /** The import's state: only a `planned` import is applied from here. */
  state: string;
  flow: string;
  /** A project file's import sends the file again with the apply; `null` until it is given. */
  file: { name: string; content_base64: string } | null;
  needsFile: boolean;
  /**
   * Read the import again: its plan changed at the source (the import keeps the new plan), or it
   * was taken elsewhere (`import_state`).
   */
  onReadAgain: () => void;
  onApplied: (applied: Applied) => void;
  /**
   * For a member without `accounts:import`: the plan to read, with no value field and no apply,
   * and a line saying who may import (the coordinator's ruling on 6f).
   */
  readOnly?: boolean;
  /** Told when an apply is sent and when it is answered (the sheet stays open meanwhile). */
  onBusy?: (busy: boolean) => void;
}) {
  const [values, setValues] = createSignal<Record<string, string>>({});
  const [copying, setCopying] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  // One key per plan: a second press or a resend of the same apply makes one import; a new plan
  // is a new request.
  const keys = new Map<string, string>();
  const keyFor = (hash: string) => {
    const known = keys.get(hash);
    if (known) return known;
    const fresh = idempotencyKey();
    keys.set(hash, fresh);
    return fresh;
  };

  const level = () => props.headingLevel ?? 3;
  const groups = () => findingsByLevel(props.plan);
  const moves = () => domainsToMove(props.plan);
  const waits = () => {
    if (props.state !== "planned") return "";
    const reason = applyWaits(props.plan, values(), copying());
    if (reason) return reason;
    if (props.needsFile && !props.file)
      return "Give the project file again: it is sent with the apply.";
    return "";
  };
  const set = (name: string, value: string) => setValues({ ...values(), [name]: value });
  // While the values are copied from the platform, the fields hold none of yours: none is shown,
  // generated or sent. Those typed stay, for when the switch is off again.
  const copied = () => copying() && props.plan.valuesCopyable;
  const working = (on: boolean) => {
    setBusy(on);
    props.onBusy?.(on);
  };
  // Once the import is past `planned`, however it got there (this page's apply, another member's,
  // an answer lost on the way), the values are of no more use: the page keeps none of them. A
  // refusal or a changed plan leaves it planned, and keeps them.
  createEffect(() => {
    if (props.state !== "planned") setValues({});
  });

  const apply = async () => {
    if (props.readOnly || busy() || waits() || props.state !== "planned") return;
    working(true);
    setProblem(null);
    // The button was disabled while it waited: after an apply the focus goes to the deployment, or
    // the import's state; after a refusal back to the button, or to why when it stays disabled.
    let focusAfter = ["[data-import-result] a[href]", "[data-import-result]"];
    try {
      const body = applyBody(props.plan, values(), copying(), props.file);
      const applied = await accounts.apply(props.importId, body, keyFor(props.plan.hash));
      props.onApplied(applied);
    } catch (e) {
      focusAfter =
        reasonOf(e) === "plan_blocked"
          ? ["[data-import-problem]"]
          : ["[data-import-apply]:not(:disabled)", "[data-import-problem]"];
      switch (reasonOf(e)) {
        case "plan_changed":
          toast("The plan changed", {
            tone: "info",
            description: "The source changed since this plan was made. Review the new plan.",
          });
          props.onReadAgain();
          break;
        case "plan_blocked":
          setProblem(`Not applied: ${say(e)}`);
          props.onReadAgain();
          break;
        case "import_state":
          // Taken or ended elsewhere (another member's apply, a resend's): the import says where it
          // is.
          setProblem(say(e) || "The import is no longer planned.");
          props.onReadAgain();
          break;
        default:
          setProblem(say(e) || "The import could not be applied.");
      }
    } finally {
      working(false);
    }
    focusSoon(...focusAfter);
  };

  return (
    <div class="space-y-6">
      <Show when={sourceFacts(props.plan).length > 0}>
        <section aria-label="The source">
          <Heading level={level()}>The source</Heading>
          <dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-sm">
            <For each={sourceFacts(props.plan)}>
              {([label, value]) => (
                <>
                  <dt class="text-muted-foreground">{label}</dt>
                  <dd class="min-w-0 break-all">{value}</dd>
                </>
              )}
            </For>
          </dl>
        </section>
      </Show>

      <Findings level={level()} title="Blockers" findings={groups().blockers} tone="danger" />

      <section aria-label="What One will create">
        <Heading level={level()}>What One will create</Heading>
        <Show
          when={props.plan.deploy}
          fallback={
            <p class="text-sm text-muted-foreground">
              This installation has no Git deploy flow: the plan cannot be applied here.
            </p>
          }
        >
          <PlanPreview rows={planRows(props.plan)} caption="the import" />
        </Show>
      </section>

      <Show when={props.plan.variables.length > 0}>
        <section aria-label="Variables">
          <Heading level={level()}>Variables</Heading>
          <Show
            when={!props.readOnly}
            fallback={
              <ul class="space-y-1 text-sm">
                <For each={props.plan.variables}>
                  {(v) => (
                    <li data-variable={v.name}>
                      <span class="font-mono text-xs font-medium">{v.name}</span>
                      <span class="text-xs text-muted-foreground">
                        {" "}
                        — {variableNeed(v, false, props.plan.valuesCopyable)}
                      </span>
                    </li>
                  )}
                </For>
              </ul>
            }
          >
            <Show when={props.plan.valuesCopyable}>
              <div class="mb-3 space-y-1">
                <Switch
                  checked={copying()}
                  onChange={setCopying}
                  label="Copy the values from the platform"
                  disabled={props.state !== "planned"}
                />
                <p class="text-xs text-muted-foreground">
                  When copied, the values go straight to the team's secrets and are never shown.
                </p>
              </div>
            </Show>
            <ul class="space-y-3">
              <For each={props.plan.variables}>
                {(v) => {
                  const id = `import-var-${v.name}`;
                  return (
                    <li
                      class="grid gap-1 sm:grid-cols-[14rem_1fr] sm:items-center"
                      data-variable={v.name}
                    >
                      <label for={id} class="min-w-0">
                        <span class="block truncate font-mono text-xs font-medium">{v.name}</span>
                        <span class="text-xs text-muted-foreground">
                          {variableNeed(v, copying(), props.plan.valuesCopyable)}
                        </span>
                      </label>
                      <div class="flex gap-2">
                        <Input
                          id={id}
                          type={v.secretLike ? "password" : "text"}
                          autocomplete="off"
                          spellcheck={false}
                          value={copied() ? "" : (values()[v.name] ?? "")}
                          disabled={props.state !== "planned" || copied()}
                          onInput={(e) => set(v.name, e.currentTarget.value)}
                        />
                        <Button
                          variant="secondary"
                          size="sm"
                          aria-label={`Generate a value for ${v.name}`}
                          disabled={props.state !== "planned" || copied()}
                          onClick={() => set(v.name, generatedValue())}
                        >
                          Generate
                        </Button>
                      </div>
                    </li>
                  );
                }}
              </For>
            </ul>
            <p class="mt-2 text-xs text-muted-foreground">
              Values go to the team's secrets when applied; this page keeps none of them.
            </p>
          </Show>
        </section>
      </Show>

      <Show when={moves().length > 0}>
        <section aria-label="Domains to move">
          <Heading level={level()}>Domains to move</Heading>
          <p class="mb-2 text-xs text-muted-foreground">
            One never moves a domain by itself: each says what to change where its records are kept.
          </p>
          <ul class="space-y-1 text-sm">
            <For each={moves()}>
              {(m) => (
                <li>
                  <span class="font-medium">{m.subject}</span>
                  <Show when={m.fix}>
                    <span class="text-muted-foreground"> — {m.fix}</span>
                  </Show>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>

      <Findings
        level={level()}
        title="Warnings"
        findings={groups().warnings.filter((f) => f.code !== "domain.move")}
        tone="warning"
      />
      <Findings
        level={level()}
        title="Notes"
        findings={groups().info.filter((f) => f.code !== "domain.move")}
        tone="info"
      />

      <Show when={props.plan.unmapped.length > 0}>
        <section aria-label="No equivalent here">
          <Heading level={level()}>No equivalent here</Heading>
          <ul class="space-y-1 text-sm">
            <For each={props.plan.unmapped}>
              {(u) => (
                <li>
                  <span class="font-medium">{u.feature}</span>
                  <Show when={u.detail}>
                    <span class="text-muted-foreground"> — {u.detail}</span>
                  </Show>
                </li>
              )}
            </For>
          </ul>
          <a
            href={docsHref("platform/connected-accounts#importers")}
            target="_blank"
            rel="noreferrer"
            class="mt-2 inline-block text-xs text-primary underline-offset-4 hover:underline"
          >
            Read about what has no equivalent<span class="sr-only"> (opens in a new tab)</span>
          </a>
        </section>
      </Show>

      <Show when={props.plan.notDone.length > 0}>
        <section aria-label="What One leaves to you">
          <Heading level={level()}>What One leaves to you</Heading>
          <ul class="list-disc space-y-1 pl-5 text-sm">
            <For each={props.plan.notDone}>{(line) => <li>{line}</li>}</For>
          </ul>
        </section>
      </Show>

      <Show when={problem()}>
        {(p) => (
          <div data-import-problem tabIndex={-1} class="rounded-md focus:outline-none">
            <Alert tone="danger" title="Not imported">
              {p()}
            </Alert>
          </div>
        )}
      </Show>

      <Show
        when={props.state === "planned"}
        fallback={
          <div
            class="flex flex-wrap items-center gap-3 rounded-md focus:outline-none"
            role="status"
            data-import-result
            tabIndex={-1}
          >
            <StatusChip
              tone={importView(props.state).tone}
              label={importView(props.state).label}
              icon={importView(props.state).icon}
            />
            <Show when={props.flow}>
              <A
                class="text-sm font-medium text-primary underline-offset-4 hover:underline"
                href={`/deploy/flows/${encodeURIComponent(props.flow)}`}
              >
                Follow the deployment
              </A>
            </Show>
            {/* Not while this page's own apply is on its way: the server takes the import before it
                makes the deployment, so a read meanwhile has no flow yet. */}
            <Show when={props.state === "applying" && !props.flow && !busy()}>
              <span class="text-sm text-muted-foreground">
                Its apply stopped part way. Whoever applied it finishes it with{" "}
                <code class="font-mono text-xs">ever-one import project {props.importId}</code> and
                the same values.
              </span>
            </Show>
          </div>
        }
      >
        <Show
          when={!props.readOnly}
          fallback={
            <p class="text-sm text-muted-foreground" data-import-read-only>
              Read-only: importing it needs a role with <code>accounts:import</code>. Ask a team
              admin for access.
            </p>
          }
        >
          <div class="flex flex-wrap items-center gap-3">
            <Button
              data-import-apply
              loading={busy()}
              disabled={waits() !== ""}
              onClick={() => void apply()}
            >
              Import and deploy
            </Button>
            <Show when={waits()}>
              {(why) => (
                <p class="text-sm text-muted-foreground" data-waits>
                  {why()}
                </p>
              )}
            </Show>
            <Show when={!waits() && groups().warnings.length > 0}>
              <Badge tone="warning">Read the warnings first</Badge>
            </Show>
          </div>
        </Show>
      </Show>
    </div>
  );
}
