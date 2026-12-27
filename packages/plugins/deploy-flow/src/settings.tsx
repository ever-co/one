/**
 * Screen 2, the settings on one screen (spec 083 plan §8), in decision 5's order: what was
 * detected and the files that decided it, where it runs, the branch, the directory (a monorepo's),
 * build and start, the port, the variables, the database, the address, push to deploy, the names.
 *
 * A typed value lives in the page's memory only: never in the address, the browser's storage, a log
 * or an error, and it leaves the page only in the create. The variable each value is for is offered
 * with every source: typed here, generated, the app's own default, the database.
 */
import { A } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  Card,
  CardContent,
  CardHeader,
  CardTitle,
  CopyAsCli,
  EmptyState,
  Field,
  Input,
  NativeSelect,
} from "@ever-one/ui";
import Server from "lucide-solid/icons/server";
import { createEffect, createResource, createSignal, For, type JSX, Show } from "solid-js";
import type { SetStoreFunction } from "solid-js/store";
import { deployFlow } from "./api";
import { list, record, text } from "./flow";
import {
  BUILDERS,
  blockersOf,
  cliCommand,
  type Detected,
  emptyRequired,
  GIT_SETTINGS,
  pinnedRef,
  type Settings,
  type Source,
  sourceOf,
  unfinished,
  withDatabase,
} from "./model";

/**
 * One part of the screen, a card with its own heading, that a finding's fix can scroll to. On a
 * phone (under 640 px) each part folds away behind a button beside its heading (plan §8). Every
 * part is unfolded whenever the screen opens, so a fix that opens it at a part finds that part
 * unfolded.
 */
function Part(props: { id: string; title: string; children: JSX.Element; hint?: string }) {
  const [open, setOpen] = createSignal(true);
  return (
    <Card id={`part-${props.id}`} aria-labelledby={`part-${props.id}-title`} role="region">
      <CardHeader>
        <div class="flex items-center justify-between gap-2">
          <CardTitle id={`part-${props.id}-title`}>{props.title}</CardTitle>
          <button
            type="button"
            class="-my-2 rounded-md px-2 text-sm text-muted-foreground hover:bg-surface-secondary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring min-h-11 sm:hidden"
            aria-expanded={open()}
            aria-controls={`part-${props.id}-body`}
            onClick={() => setOpen((o) => !o)}
          >
            {open() ? "Fold" : "Show"}
            <span class="sr-only"> {props.title}</span>
          </button>
        </div>
        <Show when={props.hint}>
          <p class="text-xs text-muted-foreground">{props.hint}</p>
        </Show>
      </CardHeader>
      <CardContent
        id={`part-${props.id}-body`}
        class={open() ? "space-y-3 text-sm" : "space-y-3 text-sm max-sm:hidden"}
      >
        {props.children}
      </CardContent>
    </Card>
  );
}

/**
 * The parts of the detection that have a part of their own on this screen, each showing the files
 * that decided it. The rest (the kind, the directory, a file the reading skipped, and every file of
 * a flow recorded before the detection said its part) are shown under Detected.
 */
const OWN_PARTS = ["build", "port", "database", "variables"];

/** The files that decided a part, as chips: each file and what it decided. */
function DecidedBy(props: { evidence: Detected["evidence"]; label: string }) {
  return (
    <Show when={props.evidence.length > 0}>
      <ul aria-label={props.label} class="flex flex-wrap gap-2">
        <For each={props.evidence}>
          {(e) => (
            <li class="break-all rounded-full bg-surface-secondary px-2 py-0.5 text-xs">
              <Show when={e.file}>
                <code class="font-mono">{e.file}</code>:{" "}
              </Show>
              {e.decided}
            </li>
          )}
        </For>
      </ul>
    </Show>
  );
}

interface Target {
  id: string;
  name: string;
  health: string;
  /** What it lacks for this deploy, each said in full. */
  lacks: { item: string; why: string }[];
  /**
   * What is said only, never a lack: the build, done elsewhere, or not known while a builder of the
   * workspace does not answer.
   */
  notes: string[];
}

/** A lack said short, beside the target's name in the list (its `why` says it in full below). */
const SHORT: Record<string, string> = {
  public_ingress: "no public address",
  build: "cannot build",
  volumes: "keeps no volumes",
};

/** The target as its option says it: its name, and why it cannot be picked. */
function optionLabel(t: Target): string {
  if (t.health === "unreachable") return `${t.name} (unreachable)`;
  if (t.lacks.length === 0) return t.name;
  return `${t.name} (${t.lacks.map((l) => SHORT[l.item] ?? l.why).join(", ")})`;
}

const SOURCES: Record<Source, string> = {
  given: "Type a value",
  generated: "Generate one",
  default: "The app's own default",
  reference: "From the database",
  unset: "Leave it unset",
};

export function SettingsStep(props: {
  detected: Detected;
  settings: Settings;
  set: SetStoreFunction<Settings>;
  typed: (name: string) => string;
  type: (name: string, value: string) => void;
  fixedProject?: string;
  /** The part a finding's fix opened the screen at. */
  focus: string | null;
  onReview: () => void;
  onBack: () => void;
}) {
  const d = () => props.detected;
  const s = props.settings;
  // Read again for each detection (a directory picked brings its own kind and port), so each
  // target's lacks are this deploy's.
  const [targets] = createResource(
    () => props.detected,
    async (detected): Promise<Target[] | null> => {
      const answer = await deployFlow.targets(detected.flow);
      if (answer === null) return null;
      return list(record(answer).targets).map((raw) => {
        const t = record(raw);
        return {
          id: text(t.id),
          name: text(t.name) || text(t.id),
          health: text(t.health),
          lacks: list(t.lacks)
            .map(record)
            .map((l) => ({ item: text(l.item), why: text(l.why) || text(l.item) }))
            .filter((l) => l.why),
          notes: list(t.notes)
            .map((n) => text(record(n).why))
            .filter(Boolean),
        };
      });
    },
  );
  /** The target picked, or the one the flow was planned for. */
  const chosen = () => s.target ?? d().asked.target ?? "";
  /** A target that cannot run this deploy is never offered, unless it is the one picked already. */
  const refused = (t: Target) =>
    t.health === "unreachable" || (t.lacks.length > 0 && t.id !== chosen());
  /**
   * The chosen target's notes: what it needs done elsewhere to run this (a build), or that whether
   * it is built is not known while a builder does not answer.
   */
  const chosenNotes = () => targets()?.find((t) => t.id === chosen())?.notes ?? [];
  /** What the chosen target lacks, once the detection was planned on it. */
  const chosenLacks = () => {
    const c = d().compatibility;
    return c.target && c.target === (s.target ?? d().asked.target) ? c.lacks : [];
  };
  /** Both, read with the target's select. */
  const targetDescribedBy = () =>
    [chosenNotes().length > 0 && "target-notes", chosenLacks().length > 0 && "target-lacks"]
      .filter(Boolean)
      .join(" ") || undefined;
  createEffect(() => {
    const part = props.focus;
    if (!part) return;
    const el = document.getElementById(`part-${part}`);
    el?.scrollIntoView({ block: "start" });
    // The part's own first control, not its fold button.
    document
      .getElementById(`part-${part}-body`)
      ?.querySelector<HTMLElement>("input, select, button")
      ?.focus();
  });
  const empty = () => emptyRequired(d(), s, (n) => props.typed(n) !== "");
  const left = () => unfinished(d(), s, (n) => props.typed(n) !== "");
  const cli = () => cliCommand(d(), s, props.fixedProject);
  // An image is run as it is: no branch, directory, build or push.
  const repository = () => !d().image;
  // The variables the database gives the app once attached (plan §8).
  const provided = () =>
    d()
      .variables.filter((v) => v.providedBy === "database")
      .map((v) => v.name);
  const decided = (part: string) => d().evidence.filter((e) => e.part === part);
  // "Change" on Detected: a detect field, like the port; the plan detects again with it. Open from
  // the start when a builder was chosen or asked, so the choice shows.
  const [changing, setChanging] = createSignal(
    s.builder !== undefined || d().asked.builder !== undefined,
  );
  // The builder the flow was asked with, when this directory does not offer it: shown (not offered)
  // until another is picked, so the detected one can always be picked back.
  const refusedBuilder = () => {
    const asked = d().asked.builder;
    return asked && !d().builders.includes(asked) ? asked : "";
  };
  const picked = () =>
    s.builder && d().builders.includes(s.builder) ? s.builder : refusedBuilder() || d().builder;
  const changeable = () =>
    d().builders.length > 1 ||
    (d().asked.builder !== undefined && d().asked.builder !== d().detectedBuilder);
  const choices = (v: Detected["variables"][number]): Source[] => {
    const out: Source[] = ["given", "generated"];
    if (v.hasDefault) out.push("default");
    if (v.providedBy === "database" && withDatabase(d(), s)) out.push("reference");
    if (!v.required && !v.hasDefault) out.push("unset");
    return out;
  };

  // The columns follow the shell's main column (`@container/main`), never the window: with the
  // assistant open beside it, a 1024 px window leaves the settings about 400 px.
  return (
    <div class="grid gap-6 @4xl/main:grid-cols-[minmax(0,1fr)_18rem]">
      <div class="min-w-0 space-y-4">
        <Part id="detected" title="Detected">
          <div class="flex flex-wrap items-center justify-between gap-2">
            <p>
              {d().image
                ? `An image, ${d().image}: it runs as it is, and nothing is built.`
                : // The detection's builder: one picked is said once the plan reads it.
                  [
                    d().kind || "unknown kind",
                    d().framework,
                    d().builder && `built by ${d().builder}`,
                  ]
                    .filter(Boolean)
                    .join(" · ")}
            </p>
            <Show when={changeable()}>
              <Button
                variant="secondary"
                size="sm"
                aria-expanded={changing()}
                aria-controls="builder-change"
                onClick={() => setChanging((c) => !c)}
              >
                Change<span class="sr-only"> how it is built</span>
              </Button>
            </Show>
          </div>
          <Show when={changing() && changeable()}>
            <div id="builder-change" class="space-y-1">
              <Field label="How it is built" for="builder">
                <NativeSelect
                  id="builder"
                  value={picked()}
                  onChange={(e) => props.set("builder", e.currentTarget.value)}
                >
                  <Show when={refusedBuilder()}>
                    <option value={refusedBuilder()} disabled>
                      {`${BUILDERS[refusedBuilder()] ?? refusedBuilder()} (not offered here)`}
                    </option>
                  </Show>
                  <For each={d().builders}>
                    {(b) => (
                      <option value={b}>
                        {(BUILDERS[b] ?? b) + (b === d().detectedBuilder ? " (detected)" : "")}
                      </option>
                    )}
                  </For>
                </NativeSelect>
              </Field>
              <p class="text-xs text-muted-foreground">
                The plan reads the repository again for it: the port and the commands follow.
              </p>
            </div>
          </Show>
          <DecidedBy
            evidence={d().evidence.filter((e) => !OWN_PARTS.includes(e.part))}
            label="What decided it"
          />
        </Part>

        <Part id="target" title="Where it runs">
          <Show when={targets() !== undefined}>
            <Show when={targets()} fallback={<p>It runs where the environment places it.</p>}>
              {(list) => (
                <Show
                  when={list().length > 0}
                  fallback={
                    <EmptyState
                      class="py-4"
                      icon={<Server class="h-5 w-5" />}
                      title="No place to run this yet"
                      description="Attach a server or connect a cluster, then come back: the flow is kept."
                      action={
                        <>
                          <A
                            href="/infrastructure/servers"
                            class="text-primary underline-offset-4 hover:underline"
                          >
                            Attach a server
                          </A>
                          <A
                            href="/infrastructure/targets"
                            class="text-primary underline-offset-4 hover:underline"
                          >
                            Connect a cluster
                          </A>
                        </>
                      }
                    />
                  }
                >
                  <Field label="Target" for="target">
                    <NativeSelect
                      id="target"
                      aria-describedby={targetDescribedBy()}
                      // The flow keeps a target it was planned for: it is shown chosen.
                      value={s.target ?? d().asked.target ?? ""}
                      onChange={(e) => props.set("target", e.currentTarget.value || undefined)}
                    >
                      <option value="" disabled={Boolean(d().asked.target)}>
                        {d().asked.target
                          ? "The environment's default (start again from the repository for it)"
                          : "The environment's default"}
                      </option>
                      <For each={list()}>
                        {(t) => (
                          <option value={t.id} disabled={refused(t)}>
                            {optionLabel(t)}
                          </option>
                        )}
                      </For>
                    </NativeSelect>
                  </Field>
                  <Show when={chosenNotes().length > 0}>
                    <div id="target-notes">
                      <For each={chosenNotes()}>
                        {(note) => <p class="text-xs text-muted-foreground">{note}</p>}
                      </For>
                    </div>
                  </Show>
                  <Show when={list().some((t) => t.lacks.length > 0 && t.id !== chosen())}>
                    <div class="text-sm text-muted-foreground">
                      <p>Not offered for this deploy:</p>
                      <ul aria-label="Targets that cannot run this" class="list-disc pl-5">
                        <For each={list().filter((t) => t.lacks.length > 0 && t.id !== chosen())}>
                          {(t) => (
                            <li class="break-words">
                              {t.name}: {t.lacks.map((l) => l.why).join("; ")}
                            </li>
                          )}
                        </For>
                      </ul>
                    </div>
                  </Show>
                  <Show when={chosenLacks().length > 0}>
                    <div id="target-lacks" class="text-sm">
                      <p class="font-medium">What this target lacks for this deploy:</p>
                      <ul aria-label="What this target lacks" class="list-disc pl-5">
                        <For each={d().compatibility.lacks}>{(why) => <li>{why}</li>}</For>
                      </ul>
                    </div>
                  </Show>
                </Show>
              )}
            </Show>
          </Show>
        </Part>

        <Show when={repository()}>
          <Part id="branch" title="Branch">
            <Field label="Branch, tag or commit" for="ref">
              <Show
                when={d().branches.length > 0}
                fallback={
                  <Input
                    id="ref"
                    value={s.ref ?? d().ref}
                    onChange={(e) => props.set("ref", e.currentTarget.value.trim() || undefined)}
                  />
                }
              >
                <NativeSelect
                  id="ref"
                  value={s.ref ?? d().ref}
                  onChange={(e) => props.set("ref", e.currentTarget.value)}
                >
                  <For each={[...new Set([d().ref, ...d().branches].filter(Boolean))]}>
                    {(b) => (
                      <option value={b}>{b === d().defaultBranch ? `${b} (default)` : b}</option>
                    )}
                  </For>
                </NativeSelect>
              </Show>
            </Field>
          </Part>
        </Show>

        <Show when={repository() && (d().monorepo || d().roots.length > 1)}>
          <Part id="root" title="Directory" hint="This repository holds several apps: pick one.">
            <fieldset class="space-y-1">
              <legend class="sr-only">Directory to deploy</legend>
              <For each={d().roots}>
                {(r) => (
                  <label class="flex items-center gap-2 pointer-coarse:min-h-11">
                    <input
                      type="radio"
                      name="root"
                      value={r.path}
                      checked={(s.root ?? d().root) === r.path}
                      onChange={() => props.set("root", r.path)}
                    />
                    <code class="font-mono">{r.path || "/"}</code>
                    <span class="text-muted-foreground">{r.framework}</span>
                  </label>
                )}
              </For>
            </fieldset>
          </Part>
        </Show>

        <Show when={repository()}>
          <Part id="build" title="Build and start">
            <For each={["install", "build", "start"] as const}>
              {(step) => (
                <Field label={step[0]?.toUpperCase() + step.slice(1)} for={`cmd-${step}`}>
                  <Input
                    id={`cmd-${step}`}
                    class="font-mono"
                    spellcheck={false}
                    value={s[step] ?? d()[step]}
                    onChange={(e) => props.set(step, e.currentTarget.value)}
                  />
                </Field>
              )}
            </For>
            <DecidedBy evidence={decided("build")} label="What decided the build and start" />
          </Part>
        </Show>

        <Part id="port" title="Port">
          <Field label="The port the app listens on" for="port">
            <Input
              id="port"
              type="number"
              min="1"
              max="65535"
              value={s.port ?? d().port ?? ""}
              onChange={(e) => {
                const n = Number(e.currentTarget.value);
                props.set("port", Number.isInteger(n) && n > 0 && n < 65536 ? n : undefined);
              }}
            />
          </Field>
          <DecidedBy evidence={decided("port")} label="What decided the port" />
        </Part>

        <Part
          id="variables"
          title="Variables"
          hint="By name. A value you type is sent once, when you deploy."
        >
          <Show
            when={d().variables.length > 0}
            fallback={<p class="text-muted-foreground">It names no variable.</p>}
          >
            <ul class="space-y-3" aria-label="Variables">
              <For each={d().variables}>
                {(v) => (
                  <li class="space-y-1.5">
                    <div class="flex flex-wrap items-center gap-2">
                      <code class="break-all font-mono font-medium">{v.name}</code>
                      <Show when={v.required}>
                        <Badge tone="warning">required</Badge>
                      </Show>
                      <Show when={v.secretLike}>
                        <Badge>secret</Badge>
                      </Show>
                    </div>
                    <div class="grid gap-2 @xl/main:grid-cols-[14rem_minmax(0,1fr)]">
                      <NativeSelect
                        id={`source-${v.name}`}
                        aria-label={`Where ${v.name}'s value comes from`}
                        value={sourceOf(v, d(), s)}
                        onChange={(e) => {
                          const chosen = e.currentTarget.value as Source;
                          props.set("sources", (m) => new Map(m).set(v.name, chosen));
                        }}
                      >
                        <For each={choices(v)}>
                          {(c) => <option value={c}>{SOURCES[c]}</option>}
                        </For>
                      </NativeSelect>
                      <Show when={sourceOf(v, d(), s) === "given"}>
                        <Input
                          id={`value-${v.name}`}
                          aria-label={`${v.name}'s value`}
                          type={v.secretLike ? "password" : "text"}
                          autocomplete={v.secretLike ? "new-password" : "off"}
                          spellcheck={false}
                          class="font-mono"
                          value={props.typed(v.name)}
                          onInput={(e) => props.type(v.name, e.currentTarget.value)}
                        />
                      </Show>
                    </div>
                  </li>
                )}
              </For>
            </ul>
          </Show>
          <DecidedBy evidence={decided("variables")} label="What named the variables" />
        </Part>

        <Part id="database" title="Database">
          <Field label="Database" for="database">
            <NativeSelect
              id="database"
              value={
                s.database?.startsWith("res_")
                  ? "existing"
                  : (s.database ?? (d().database ? "create" : "none"))
              }
              onChange={(e) => {
                const v = e.currentTarget.value;
                props.set("database", v === "existing" ? "res_" : v);
              }}
            >
              <Show when={d().database}>
                <option value="create">Create one: {d().database}, on the same target</option>
              </Show>
              <option value="none">None</option>
              <option value="existing">Use an existing one</option>
            </NativeSelect>
          </Field>
          <Show when={s.database?.startsWith("res_")}>
            <Field label="The database's id" for="database-id">
              <Input
                id="database-id"
                class="font-mono"
                placeholder="res_…"
                value={s.database === "res_" ? "" : s.database}
                onChange={(e) => props.set("database", e.currentTarget.value.trim() || "res_")}
              />
            </Field>
          </Show>
          <Show when={withDatabase(d(), s) && provided().length > 0}>
            <p>
              It gives the app{" "}
              <For each={provided()}>
                {(name, i) => (
                  <>
                    {i() > 0 ? ", " : ""}
                    <code class="font-mono">{name}</code>
                  </>
                )}
              </For>
              , once attached.
            </p>
          </Show>
          <Show when={d().database && d().databaseBecause.length > 0}>
            <p class="text-xs text-muted-foreground">
              Asked for by {d().databaseBecause.join(", ")}.
            </p>
          </Show>
          <DecidedBy evidence={decided("database")} label="What asked for the database" />
        </Part>

        <Part id="domain" title="Address">
          <Field
            label="Address"
            for="domain"
            hint="An address is given once the edge is installed here; the plan says when it is not."
          >
            <NativeSelect
              id="domain"
              value={s.domain === undefined || s.domain === "generated" ? "generated" : "custom"}
              onChange={(e) =>
                props.set("domain", e.currentTarget.value === "generated" ? undefined : "")
              }
            >
              <option value="generated">A generated address</option>
              <option value="custom">My own domain</option>
            </NativeSelect>
          </Field>
          <Show when={s.domain !== undefined && s.domain !== "generated"}>
            <Field label="Host name" for="domain-host">
              <Input
                id="domain-host"
                placeholder="shop.example.com"
                value={s.domain ?? ""}
                onChange={(e) => props.set("domain", e.currentTarget.value.trim())}
              />
            </Field>
          </Show>
        </Part>

        <Show when={repository()}>
          <Part id="push" title="Push to deploy">
            <Show
              when={d().connection}
              fallback={
                <p>
                  Off: a public repository read without a connection cannot tell this platform about
                  a push.{" "}
                  <A href={GIT_SETTINGS} class="text-primary underline-offset-4 hover:underline">
                    Connect the Git host
                  </A>{" "}
                  to deploy every push.
                </p>
              }
            >
              <Show
                when={!pinnedRef(d(), s)}
                fallback={
                  <p>
                    Off: {d().refKind === "tag" ? "a tag" : "a commit"} never moves, so no push
                    deploys it. Pick a branch to deploy every push.
                  </p>
                }
              >
                <label class="flex items-center gap-2 pointer-coarse:min-h-11">
                  <input
                    type="checkbox"
                    checked={s.push !== false}
                    onChange={(e) => props.set("push", e.currentTarget.checked ? undefined : false)}
                  />
                  Deploy every push to the branch
                </label>
              </Show>
            </Show>
          </Part>
        </Show>

        <Part id="names" title="Names">
          <Field
            label="Project"
            for="project"
            hint={
              props.fixedProject
                ? "This project."
                : "An existing project's slug, or a new one's name (default: the repository's name)."
            }
          >
            <Input
              id="project"
              value={props.fixedProject ?? s.project ?? ""}
              readOnly={Boolean(props.fixedProject)}
              placeholder={d().repo.split("/").pop() ?? ""}
              onChange={(e) => props.set("project", e.currentTarget.value.trim() || undefined)}
            />
          </Field>
          <Field label="Environment" for="environment">
            <Input
              id="environment"
              value={s.environment ?? ""}
              placeholder="production"
              onChange={(e) => props.set("environment", e.currentTarget.value.trim() || undefined)}
            />
          </Field>
          <Field label="The app's name" for="name">
            <Input
              id="name"
              value={s.name ?? ""}
              placeholder={d().repo.split("/").pop() ?? ""}
              onChange={(e) => props.set("name", e.currentTarget.value.trim() || undefined)}
            />
          </Field>
        </Part>
      </div>

      <aside class="h-fit space-y-3 @4xl/main:sticky @4xl/main:top-4" aria-label="Summary">
        <Card>
          <CardHeader>
            <CardTitle>What it makes</CardTitle>
          </CardHeader>
          <CardContent class="space-y-1 text-sm">
            <p>{props.fixedProject ? `In the project ${props.fixedProject}` : "A project"}</p>
            <p>The app {s.name || d().repo.split("/").pop()}</p>
            <Show when={withDatabase(d(), s)}>
              <p>A database</p>
            </Show>
            <p>{d().variables.length} variables, by name</p>
            <p class="text-muted-foreground">The plan, next, says each one exactly.</p>
            <Show when={blockersOf(d()).length > 0}>
              <div class="pt-2">
                <p class="font-medium text-destructive">Blockers</p>
                <ul aria-label="Blockers found" class="list-disc space-y-1 pl-5">
                  <For each={blockersOf(d())}>
                    {(f) => (
                      <li class="break-words">
                        <code class="font-mono">{f.code}</code>: {f.fix}
                      </li>
                    )}
                  </For>
                </ul>
              </div>
            </Show>
          </CardContent>
        </Card>
      </aside>

      {/* Edge to edge on a narrow page: the shell's own padding (`px-4 @sm/main:px-6
          @3xl/main:px-8`) taken back, then given to the bar. */}
      <div class="sticky bottom-0 z-10 -mx-4 space-y-2 border-t border-border bg-background px-4 py-3 @sm/main:-mx-6 @sm/main:px-6 @3xl/main:-mx-8 @3xl/main:px-8 @4xl/main:col-span-2 @4xl/main:static @4xl/main:mx-0 @4xl/main:border-0 @4xl/main:p-0">
        <Show when={empty().length > 0}>
          <p role="status" class="text-sm text-destructive">
            {empty().length === 1
              ? "1 required variable is"
              : `${empty().length} required variables are`}{" "}
            empty: {empty().join(", ")}
          </p>
        </Show>
        <Show when={left().length > 0}>
          <ul aria-label="Still to choose" class="space-y-1 text-sm text-destructive">
            <For each={left()}>{(l) => <li>{l}</li>}</For>
          </ul>
        </Show>
        <div class="flex flex-wrap items-center gap-3">
          <Button variant="secondary" onClick={() => props.onBack()}>
            Back
          </Button>
          <Button
            disabled={empty().length > 0 || left().length > 0}
            onClick={() => props.onReview()}
          >
            Review plan
          </Button>
        </div>
        <CopyAsCli command={cli().command} />
        <For each={cli().notes}>{(n) => <p class="text-xs text-muted-foreground">{n}</p>}</For>
      </div>
    </div>
  );
}
