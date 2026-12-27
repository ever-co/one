/**
 * Adopting what was found (spec 080 decisions 20–24): a plan first, in a sheet that says before
 * anything else that nothing on the server changes; per item the name it gets, what it will
 * answer to there and why not more, what comes with it and the notes to read first; what cannot
 * be adopted, and why. Confirming sends the plan's digest, so a person adopts exactly what they
 * read; when the place changed in between, the sheet asks to review the new plan.
 */
import { Alert, Button, Input, NativeSelect, Sheet, toast } from "@ever-one/ui";
import { createResource, createSignal, For, Match, onMount, Show, Switch } from "solid-js";
import { discovery, environmentChoices, projectChoices, reasonOf, say } from "./api";
import {
  adoptBody,
  answersTo,
  BUILT_IN_ENVIRONMENTS,
  DEFAULT_ENVIRONMENT,
  DEFAULT_PROJECT,
  type Item,
  type Kind,
  kindOfKey,
  kindTitle,
  list,
  nameOf,
  notesList,
  type Plan,
  type PlanEntry,
  placeWord,
  record,
  refusalWords,
  text,
  validName,
  type Where,
} from "./model";
import { Guard, NoteLine, Words } from "./parts";

/** What the sheet shows of one planned item (a card; its list item and guard are the caller's). */
function Planned(props: {
  entry: PlanEntry;
  items: Item[];
  kinds: Kind[];
  name: string;
  onName: (name: string) => void;
}) {
  const item = () => props.items.find((i) => i.id === props.entry.item_id);
  const itemNotes = () => {
    const found = item();
    return found ? notesList(found) : [];
  };
  const manager = () => {
    const note = itemNotes().find((n) => n.code === "manager.observe_only");
    const value = record(note?.data).manager;
    return typeof value === "string" ? text(value) : undefined;
  };
  const answers = () => answersTo(props.entry, manager());
  const comes = () =>
    list(props.entry.includes).map((key) => {
      const found = props.items.find((i) => i.key === key);
      return found ? nameOf(found) : text(key);
    });
  const fieldId = () => `adopt-name-${props.entry.item_id}`;
  const problem = () => validName(props.name);
  const notes = () =>
    list(props.entry.notes).map(
      (code) => itemNotes().find((n) => n.code === code) ?? { code: text(code) },
    );

  return (
    <div>
      <div class="flex flex-wrap items-baseline justify-between gap-2">
        <p class="font-medium">
          <Words value={item() ? nameOf(item() as Item) : props.entry.name} />
        </p>
        <span class="text-xs text-muted-foreground">
          <Words value={kindTitle(props.entry.kind, props.kinds)} />
        </span>
      </div>
      <div class="mt-3 space-y-3 text-sm">
        <div>
          <label for={fieldId()} class="mb-1 block text-xs font-medium">
            Name in Ever One
          </label>
          <Input
            id={fieldId()}
            value={props.name}
            maxLength={200}
            aria-invalid={problem() ? "true" : undefined}
            onInput={(e) => props.onName(e.currentTarget.value)}
          />
          <Show when={problem()}>
            {(text) => (
              <p class="mt-1 text-xs text-destructive" role="alert">
                {text()}
              </p>
            )}
          </Show>
        </div>
        <div>
          <p class="text-xs font-medium text-muted-foreground">Will answer to</p>
          <p data-answers>{answers().line}</p>
          <Show when={answers().reason && answers().missing.length === 0}>
            <p class="text-xs text-muted-foreground">Only its status: {answers().reason}.</p>
          </Show>
          <For each={answers().missing}>
            {(m) => (
              <p class="text-xs text-muted-foreground">
                Not {m.verbs}: {m.why}.
              </p>
            )}
          </For>
        </div>
        <Show when={comes().length > 0}>
          <div>
            <p class="text-xs font-medium text-muted-foreground">Comes with it</p>
            <p>
              <Words value={comes().join(", ")} />
            </p>
          </div>
        </Show>
        <Show when={notes().length > 0}>
          <div>
            <p class="mb-1 text-xs font-medium text-muted-foreground">Read first</p>
            <ul class="space-y-1.5">
              <For each={notes()}>
                {(note) => (
                  <NoteLine
                    note={note}
                    kind={text(props.entry.kind)}
                    place={text(props.entry.source_kind)}
                  />
                )}
              </For>
            </ul>
          </div>
        </Show>
      </div>
    </div>
  );
}

/**
 * Where the adopted things go (decision 22): a project of the team and one of its environments.
 * The default is shown as such ("Imported", made when missing, and `production`); when the
 * projects cannot be read, the default is all there is.
 */
export function Destination(props: { where: Where; onChange: (where: Where) => void }) {
  const [projects] = createResource(projectChoices);
  const [named] = createResource(
    () => props.where.project || null,
    (slug) => environmentChoices(slug),
  );
  const environments = () => {
    const listed = props.where.project ? named() : null;
    return listed && listed.length > 0 ? listed : BUILT_IN_ENVIRONMENTS;
  };
  const choices = () => (projects() ?? []).filter((p) => p.slug !== DEFAULT_PROJECT.toLowerCase());
  return (
    <section class="mb-5" aria-label="Where they go">
      <p class="mb-2 text-sm text-muted-foreground">
        Each becomes a resource of a project, where it shows with its status, logs and buttons.
      </p>
      <div class="grid gap-3 sm:grid-cols-2">
        <div>
          <label for="adopt-project" class="mb-1 block text-xs font-medium">
            Project
          </label>
          <NativeSelect
            id="adopt-project"
            value={props.where.project}
            onChange={(e) =>
              props.onChange({ project: e.currentTarget.value, environment: DEFAULT_ENVIRONMENT })
            }
          >
            <option value="">{DEFAULT_PROJECT} (the default, made if missing)</option>
            <For each={choices()}>{(p) => <option value={p.slug}>{p.name}</option>}</For>
          </NativeSelect>
        </div>
        <div>
          <label for="adopt-environment" class="mb-1 block text-xs font-medium">
            Environment
          </label>
          <NativeSelect
            id="adopt-environment"
            value={props.where.environment}
            onChange={(e) =>
              props.onChange({ project: props.where.project, environment: e.currentTarget.value })
            }
          >
            <For each={environments()}>
              {(name) => (
                <option value={name}>
                  {name === DEFAULT_ENVIRONMENT ? `${name} (the default)` : name}
                </option>
              )}
            </For>
          </NativeSelect>
        </div>
      </div>
      <Show when={projects() === null}>
        <p class="mt-1 text-xs text-muted-foreground">
          Your role cannot list the team's projects: they go to {DEFAULT_PROJECT}.
        </p>
      </Show>
    </section>
  );
}

/** The plan sheet itself, for a plan already made. */
export function PlanSheet(props: {
  plan: Plan;
  items: Item[];
  kinds: Kind[];
  placeKind: string;
  /** A refusal of the last confirmation, in words, and whether reviewing again may fix it. */
  problem: { text: string; review: boolean } | null;
  busy: boolean;
  reviewing: boolean;
  onConfirm: (names: Record<string, string>, where: Where) => void;
  onReview: () => void;
  onClose: () => void;
}) {
  const [names, setNames] = createSignal<Record<string, string>>(
    Object.fromEntries(props.plan.plans.map((p) => [p.item_id, text(p.name)])),
  );
  const [where, setWhere] = createSignal<Where>({
    project: "",
    environment: DEFAULT_ENVIRONMENT,
  });
  const typed = (id: string, fallback: string) => names()[id] ?? text(fallback);
  const invalid = () => props.plan.plans.some((p) => validName(typed(p.item_id, p.name)));
  const count = () => props.plan.plans.length;
  const word = () => placeWord(props.placeKind);
  const refusedName = (r: { item_id: string; item: string }) => {
    const found = props.items.find((i) => i.id === r.item_id);
    return found ? nameOf(found) : text(r.item);
  };

  return (
    <Sheet
      open
      onOpenChange={(open) => {
        if (!open) props.onClose();
      }}
      title={count() === 1 ? "Adopt 1 thing" : `Adopt ${count()} things`}
      description={`Nothing on the ${word()} changes.`}
      footer={
        <>
          <Button variant="ghost" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Show
            when={!props.problem?.review}
            fallback={
              <Button loading={props.reviewing} onClick={() => props.onReview()}>
                Review again
              </Button>
            }
          >
            <Button
              disabled={count() === 0 || invalid()}
              loading={props.busy}
              onClick={() => props.onConfirm(names(), where())}
            >
              {count() === 1 ? "Adopt" : `Adopt ${count()}`}
            </Button>
          </Show>
        </>
      }
    >
      <Alert tone="success" class="mb-5">
        Adopting is a record in Ever One that says these are yours. Nothing is created, changed,
        restarted or relabelled on the {word()}, and releasing them later leaves it as it is.
      </Alert>
      <Show when={count() > 0}>
        <Destination where={where()} onChange={setWhere} />
      </Show>
      <Show when={props.problem}>
        {(p) => (
          <Alert tone={p().review ? "warning" : "danger"} class="mb-4" title="Not adopted">
            {p().text}
          </Alert>
        )}
      </Show>
      <Switch>
        <Match when={count() > 0}>
          <ul class="space-y-3" aria-label="What will be adopted">
            <For each={props.plan.plans}>
              {(entry) => (
                <li
                  class="rounded-lg border border-border bg-card p-4"
                  data-plan-item={entry.item_id}
                >
                  <Guard itemKey={entry.item}>
                    <Planned
                      entry={entry}
                      items={props.items}
                      kinds={props.kinds}
                      name={typed(entry.item_id, entry.name)}
                      onName={(name) => setNames({ ...names(), [entry.item_id]: name })}
                    />
                  </Guard>
                </li>
              )}
            </For>
          </ul>
        </Match>
        <Match when={count() === 0}>
          <p class="text-sm text-muted-foreground">Nothing chosen can be adopted.</p>
        </Match>
      </Switch>
      <Show when={props.plan.refused.length > 0}>
        <section class="mt-6">
          <h3 class="mb-2 text-sm font-semibold">Cannot be adopted</h3>
          <ul class="space-y-2 text-sm" aria-label="Cannot be adopted">
            <For each={props.plan.refused}>
              {(r) => (
                <li data-refused={r.item_id}>
                  <span class="font-medium">
                    <Words value={refusedName(r)} />
                  </span>
                  <span class="text-muted-foreground">
                    {" "}
                    —{" "}
                    {refusalWords(
                      r.reason,
                      props.kinds.find((k) => k.id === kindOfKey(r.item)),
                      r.detail,
                    )}
                  </span>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>
    </Sheet>
  );
}

/**
 * The whole flow for `ids`: make the plan, show it, adopt on confirmation. `onDone(adopted)` closes
 * it (`true` when something was adopted, so the page reads its lists again).
 */
export function AdoptFlow(props: {
  ids: string[];
  items: Item[];
  kinds: Kind[];
  placeKind: string;
  onDone: (adopted: boolean) => void;
}) {
  const [plan, setPlan] = createSignal<Plan | null>(null);
  const [problem, setProblem] = createSignal<{ text: string; review: boolean } | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [reviewing, setReviewing] = createSignal(false);

  const makePlan = async () => {
    try {
      setPlan(await discovery.plan(props.ids));
      setProblem(null);
    } catch (e) {
      if (plan()) {
        setProblem({ text: say(e), review: false });
        return;
      }
      toast("Could not plan the adoption", { tone: "danger", description: say(e) });
      props.onDone(false);
    }
  };
  onMount(() => void makePlan());

  const confirm = async (names: Record<string, string>, where: Where) => {
    const current = plan();
    if (!current) return;
    setBusy(true);
    setProblem(null);
    try {
      const done = await discovery.adopt(adoptBody(current, names, where));
      const n = done.adoptions.length;
      toast(n === 1 ? "Adopted" : `Adopted ${n}`, {
        tone: "success",
        description: `Nothing on the ${placeWord(props.placeKind)} changed. See them under Adopted.`,
      });
      props.onDone(true);
    } catch (e) {
      const reason = reasonOf(e);
      if (reason === "plan_changed") {
        setProblem({
          text: "What was found changed since this plan was made. Review the new plan before adopting.",
          review: true,
        });
      } else if (reason === "project_gone") {
        // Not a changed plan: planning again would not help, choosing where they go would.
        setProblem({
          text: "The project or environment was deleted while the adoption was being made, so nothing was adopted. Choose where the resources go and adopt again.",
          review: false,
        });
      } else if (reason === "adoption_refused") {
        setProblem({
          text: `${say(e)} Review the plan again to see what can be adopted now.`,
          review: true,
        });
      } else {
        setProblem({ text: say(e), review: false });
      }
    } finally {
      setBusy(false);
    }
  };

  const review = async () => {
    setReviewing(true);
    try {
      await makePlan();
    } finally {
      setReviewing(false);
    }
  };

  // Keyed: each new plan gets a fresh sheet, so names typed for an older plan do not carry over.
  return (
    <Show when={plan()} keyed>
      {(p) => (
        <PlanSheet
          plan={p}
          items={props.items}
          kinds={props.kinds}
          placeKind={props.placeKind}
          problem={problem()}
          busy={busy()}
          reviewing={reviewing()}
          onConfirm={(names, where) => void confirm(names, where)}
          onReview={() => void review()}
          onClose={() => props.onDone(false)}
        />
      )}
    </Show>
  );
}
