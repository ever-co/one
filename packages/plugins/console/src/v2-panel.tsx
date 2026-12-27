/**
 * Console v2 beside the terminal (spec 008): the grouped command palette, the teaching verbs,
 * `/plan` with its preview link (a link, never an iframe), checkpoints with rewind, background
 * workers, the active profile, hook decisions and the validate report. Every action goes through
 * the session's own relay. A palette choice, a plan and a rewind are typed into `0` for the person
 * to read and submit with Enter (the framework then runs them under its own permission mode); the
 * teaching verbs are typed ops the relay checks.
 */
import { Badge, Button, Input } from "@ever-one/ui";
import { createEffect, createMemo, createSignal, For, on, Show } from "solid-js";
import commands from "./commands.json";
import type { SessionControls } from "./terminal";
import { clean, palette, type V2State } from "./v2";

function Heading(props: { children: string }) {
  return (
    <h3 class="mb-2 text-xs font-medium tracking-wide text-muted-foreground uppercase">
      {props.children}
    </h3>
  );
}

/** The longest guidance one `0 memory` op carries (the relay refuses more). */
const MAX_MEMORY = 4096;

export default function V2Panel(props: {
  state: V2State;
  writable: boolean;
  controls: SessionControls | null;
  /** The latest refusal of an op this page sent. */
  refused?: { id: string | null; message: string } | null;
}) {
  const [query, setQuery] = createSignal("");
  const [memory, setMemory] = createSignal("");
  // Guidance sent but not yet answered: a refusal puts it back in the box, so nothing typed is
  // lost.
  const [pending, setPending] = createSignal<{ id: string; text: string } | null>(null);
  createEffect(
    on(
      () => props.refused,
      (r) => {
        const p = pending();
        if (r && p && r.id === p.id) {
          setMemory(p.text);
          setPending(null);
        }
      },
      { defer: true },
    ),
  );
  const [intent, setIntent] = createSignal("");
  const groups = createMemo(() =>
    palette(commands.groups as Record<string, string[]>, props.state.mcp, query()),
  );
  const can = () => props.writable && props.controls !== null;
  const op = (o: Record<string, unknown>) => props.controls?.op(o) ?? null;
  const latest = () => props.state.notices[props.state.notices.length - 1];

  return (
    <aside class="space-y-5 text-sm" aria-label="Console tools">
      <div class="flex flex-wrap items-center gap-2">
        <span class="text-xs text-muted-foreground">Profile</span>
        <Badge tone={props.state.profile ? "info" : "neutral"}>
          {props.state.profile ?? "default"}
        </Badge>
      </div>
      <p class="min-h-4 text-xs text-muted-foreground" aria-live="polite">
        {latest()?.text ?? ""}
      </p>

      <div aria-live="polite">
        <Show when={props.state.plan}>
          {(plan) => (
            <div class="rounded-md border border-border p-3">
              <Heading>Plan proposal</Heading>
              <p>{plan().dataDiffSummary || "A change set is ready."}</p>
              <p class="mt-1 text-xs text-muted-foreground">Nothing is applied in plan mode.</p>
              <a
                class="mt-2 inline-block text-xs underline"
                href={plan().previewRenderUrl}
                target="_blank"
                rel="noopener noreferrer"
              >
                Open the preview
              </a>
            </div>
          )}
        </Show>
      </div>

      <section>
        <Heading>Commands</Heading>
        <label for="console-palette" class="sr-only">
          Find a command
        </label>
        <Input
          id="console-palette"
          type="search"
          placeholder="Find a command"
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
        />
        <div class="mt-2 max-h-64 space-y-3 overflow-y-auto">
          <For each={groups()}>
            {(g) => (
              <fieldset>
                <legend class="mb-1 text-xs text-muted-foreground">{g.label}</legend>
                <div class="flex flex-wrap gap-1">
                  <For each={g.commands}>
                    {(c) => (
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={!can()}
                        aria-label={`Type ${c.slash} into the console`}
                        onClick={() => props.controls?.type(`${c.slash} `)}
                      >
                        <code>{c.slash}</code>
                      </Button>
                    )}
                  </For>
                </div>
              </fieldset>
            )}
          </For>
        </div>
      </section>

      <section>
        <Heading>Teach</Heading>
        <div class="flex flex-wrap gap-2">
          <Button
            size="sm"
            variant="secondary"
            disabled={!can()}
            onClick={() => op({ kind: "teach", verb: "init" })}
          >
            0 init
          </Button>
          <Button
            size="sm"
            variant="secondary"
            disabled={!can()}
            onClick={() => op({ kind: "teach", verb: "validate" })}
          >
            0 validate
          </Button>
        </div>
        <form
          class="mt-2 flex gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            const edit = memory().trim();
            if (!edit) return;
            const id = op({ kind: "teach", verb: "memory", edit });
            if (id) setPending({ id, text: edit });
            setMemory("");
          }}
        >
          <label for="console-memory" class="sr-only">
            Guidance to add to .ever/instructions.md
          </label>
          <Input
            id="console-memory"
            placeholder="Add guidance (0 memory)"
            maxLength={MAX_MEMORY}
            value={memory()}
            disabled={!can()}
            onInput={(e) => setMemory(e.currentTarget.value)}
          />
          <Button size="sm" type="submit" disabled={!can() || !memory().trim()}>
            Add
          </Button>
        </form>
        <div aria-live="polite">
          <Show when={props.state.validate}>
            {(r) => (
              <div class="mt-2 rounded-md border border-border p-2 text-xs">
                <Show
                  when={!clean(r())}
                  fallback={<p>The quick check found no problems in ever.yml and .ever/.</p>}
                >
                  <ul class="list-disc space-y-0.5 pl-4">
                    <For each={[...r().schemaErrors, ...r().staleFacts, ...r().contradictions]}>
                      {(line) => <li>{line}</li>}
                    </For>
                  </ul>
                </Show>
              </div>
            )}
          </Show>
        </div>
      </section>

      <section>
        <Heading>Plan</Heading>
        <form
          class="flex gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            const what = intent().trim();
            if (!what) return;
            // Typed for the person to read and submit: nothing runs until they press Enter.
            props.controls?.type(`/plan ${what}`);
            setIntent("");
          }}
        >
          <label for="console-plan" class="sr-only">
            What to plan
          </label>
          <Input
            id="console-plan"
            placeholder="What should change?"
            value={intent()}
            disabled={!can()}
            onInput={(e) => setIntent(e.currentTarget.value)}
          />
          <Button size="sm" type="submit" disabled={!can() || !intent().trim()}>
            Plan
          </Button>
        </form>
        <p class="mt-1 text-xs text-muted-foreground">
          Typed into the console: press Enter there to run it.
        </p>
      </section>

      <Show when={props.state.checkpoints.length > 0}>
        <section>
          <Heading>Checkpoints</Heading>
          <ul class="space-y-1">
            <For each={[...props.state.checkpoints].reverse()}>
              {(c) => (
                <li class="flex items-center justify-between gap-2">
                  <code class="truncate text-xs">{c.checkpointId}</code>
                  <Button
                    size="sm"
                    variant="ghost"
                    disabled={!can()}
                    aria-label={`Type /rewind ${c.checkpointId} into the console`}
                    onClick={() => props.controls?.type(`/rewind ${c.checkpointId}`)}
                  >
                    Rewind
                  </Button>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>

      <Show when={props.state.workers.length > 0}>
        <section>
          <Heading>Background workers</Heading>
          <ul class="space-y-1">
            <For each={props.state.workers}>
              {(w) => (
                <li class="flex items-center justify-between gap-2">
                  <span>{w.agentName}</span>
                  <Badge
                    tone={
                      w.status === "done"
                        ? "success"
                        : w.status === "error"
                          ? "danger"
                          : w.status === "unknown"
                            ? "neutral"
                            : "info"
                    }
                  >
                    {w.status === "unknown" ? "earlier" : w.status}
                  </Badge>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>

      <Show when={props.state.hooks.length > 0}>
        <section>
          <Heading>Hooks</Heading>
          <ul class="space-y-1 text-xs">
            <For each={[...props.state.hooks].reverse()}>
              {(h) => (
                <li>
                  {h.event}
                  {h.tool ? ` · ${h.tool}` : ""}: <strong>{h.decision}</strong>
                </li>
              )}
            </For>
          </ul>
        </section>
      </Show>
    </aside>
  );
}
