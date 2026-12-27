/**
 * `/deploy/git` and `/projects/:p/deploy/git` (the project fixed): deploy a Git repository in one
 * flow (spec 083 plan §8, screens 1–3; H62). The repository is read, the settings are on one
 * screen, the plan is reviewed, and "Deploy" creates the flow and opens its follow page.
 *
 * The values typed for variables are held by this page in memory only: never in the address, the
 * browser's storage, a log or an error. They leave the page only in the create. They are dropped
 * once the flow is created, when the session ends (the plan or the create answers 401), when the
 * person goes back to the repository, and when the page closes. A create refused for another reason
 * keeps them, so the person fixes what it says and deploys again without typing them again.
 */
import { useNavigate, useParams } from "@ever-one/plugin-sdk";
import { PageHeader } from "@ever-one/ui";
import GitBranch from "lucide-solid/icons/git-branch";
import { createEffect, createSignal, Match, on, onCleanup, Switch } from "solid-js";
import { createStore, reconcile } from "solid-js/store";
import type { Detected, Settings } from "../model";
import { noSettings, sourceOf } from "../model";
import { RepositoryStep } from "../repository";
import { ReviewStep } from "../review";
import { SettingsStep } from "../settings";

type Stage = "repository" | "settings" | "review";

/** The controls a step's focus may go to: native, and enabled. */
const CONTROLS =
  "input:not([disabled]), select:not([disabled]), textarea:not([disabled]), button:not([disabled]), a[href]";

/** Whether the keyboard's focus was lost: on nothing, or on a control that is gone. */
const focusLost = () => {
  const active = document.activeElement;
  return !active || active === document.body || !active.isConnected;
};

const STAGES: { id: Stage; label: string }[] = [
  { id: "repository", label: "Repository" },
  { id: "settings", label: "Settings" },
  { id: "review", label: "Review" },
];

export default function DeployPage() {
  const params = useParams<{ p?: string }>();
  const navigate = useNavigate();
  const fixedProject = () => params.p || undefined;
  const [stage, setStage] = createSignal<Stage>("repository");
  const [detected, setDetected] = createSignal<Detected | null>(null);
  const [settings, setSettings] = createStore<Settings>(noSettings());
  const [focus, setFocus] = createSignal<string | null>(null);
  // The typed values, by name: this page's memory only. A map, so a variable named `constructor`
  // has no value until one is typed.
  const [typed, setTyped] = createSignal<ReadonlyMap<string, string>>(new Map());
  const drop = () => setTyped(new Map());
  onCleanup(drop);

  // A step that replaces another takes the keyboard's focus to its first control, as the app's
  // other screens do, but only when the focus was lost with the control that opened it: never
  // from where the person put it. The review's first control shows with its plan; back at the
  // repository it is the field. A fix's part of the settings takes the focus itself (`focus`).
  let body: HTMLDivElement | undefined;
  createEffect(
    on(
      stage,
      () => {
        /** Gives the focus to the step's first control if it was lost; whether there is one. */
        const give = () => {
          const first = body?.querySelector<HTMLElement>(CONTROLS);
          if (first && focusLost()) first.focus();
          return first !== undefined && first !== null;
        };
        if (give()) return;
        const watch = new MutationObserver(() => {
          if (give()) watch.disconnect();
        });
        if (body) watch.observe(body, { childList: true, subtree: true });
        onCleanup(() => watch.disconnect());
      },
      { defer: true },
    ),
  );

  /**
   * The values the create sends: those typed for the detection's own variables given here, by name.
   * A value typed for a variable the detection no longer names (another directory picked, which a
   * plan detected again) stays typed, never sent: the plan has no such variable, so the create
   * would be refused.
   */
  const values = () => {
    const d = detected();
    if (!d) return {};
    const out: [string, string][] = [];
    for (const v of d.variables) {
      const value = typed().get(v.name);
      if (value && sourceOf(v, d, settings) === "given") out.push([v.name, value]);
    }
    // Each name an own property: `__proto__`'s value is sent, never dropped.
    return Object.fromEntries(out);
  };

  return (
    <div class="mx-auto w-full max-w-5xl pb-24 @4xl/main:pb-0">
      <PageHeader
        title="Deploy from a Git repository"
        description={
          fixedProject()
            ? `Into the project ${fixedProject()}: read it, check the settings, review the plan, deploy.`
            : "Read it, check the settings, review the plan, deploy."
        }
        icon={<GitBranch class="h-4 w-4" />}
        docs="platform/deploy-from-git#deploying-a-repository"
      />
      <ol aria-label="Steps" class="mb-6 flex flex-wrap gap-2 text-sm">
        {STAGES.map((s, i) => (
          <li
            aria-current={stage() === s.id ? "step" : undefined}
            class={
              // The current step in the app's own current-item colours, ringed: primary text on a
              // primary tint reads 4.48:1 in light, under the 4.5 text needs.
              stage() === s.id
                ? "rounded-full bg-surface-secondary px-3 py-1 font-medium text-foreground ring-1 ring-primary"
                : "rounded-full px-3 py-1 text-muted-foreground"
            }
          >
            {i + 1}. {s.label}
          </li>
        ))}
      </ol>
      <div ref={body}>
        <Switch>
          <Match when={stage() === "repository"}>
            <RepositoryStep
              onDetected={(d) => {
                // What was typed was dropped on the way back here (`onBack`): the repository is
                // reached only from the settings or at the start. Every choice made for the last
                // repository goes too: a store given an object at its root merges it, so the
                // settings are replaced whole.
                setSettings(reconcile(noSettings()));
                setDetected(d);
                setFocus(null);
                setStage("settings");
              }}
            />
          </Match>
          <Match when={stage() === "settings" && detected()}>
            {(d) => (
              <SettingsStep
                detected={d()}
                settings={settings}
                set={setSettings}
                typed={(name) => typed().get(name) ?? ""}
                type={(name, value) => setTyped((t) => new Map(t).set(name, value))}
                fixedProject={fixedProject()}
                focus={focus()}
                onBack={() => {
                  drop();
                  setStage("repository");
                }}
                onReview={() => setStage("review")}
              />
            )}
          </Match>
          <Match when={stage() === "review" && detected()}>
            {(d) => (
              <ReviewStep
                detected={d()}
                settings={settings}
                fixedProject={fixedProject()}
                values={values}
                onDetected={setDetected}
                onChange={(part) => {
                  setFocus(part);
                  setStage("settings");
                }}
                onSignedOut={drop}
                onCreated={(flow) => {
                  drop();
                  navigate(`/deploy/flows/${encodeURIComponent(flow)}`);
                }}
              />
            )}
          </Match>
        </Switch>
      </div>
    </div>
  );
}
