/**
 * `@ever-one/programs` — durable programs in the console (spec 023 decision 14).
 *
 * `ProgramTimeline` shows a program's steps as a timeline (label, start, end, attempts, last
 * error) and a Cancel button when the program accepts `cancel`. Any kind page embeds it for its
 * subject (`<ProgramTimeline subject={resource.id} />`); it follows the workspace's `programs:`
 * topic, so it updates live. Cancel goes through the `programs.cancel` action, the same function
 * the REST route, the CLI and MCP reach; the API decides who may.
 */
import { api, me, problemMessage, useLiveQuery } from "@ever-one/plugin-sdk";
import { Button, formatDateTime, Loaded, StatusChip, toast } from "@ever-one/ui";
import { createSignal, For, Show } from "solid-js";
import {
  ended,
  kindLabel,
  type ProgramEvent,
  type ProgramView,
  steps,
  topicFor,
  waiting,
  wakeable,
  words,
} from "./timeline";

export * from "./timeline";

/** Cancels a program through the `programs.cancel` action; it stops at its next step. */
export function cancelProgram(id: string, reason?: string): Promise<ProgramView> {
  return api.post<ProgramView>("/v1/actions/programs.cancel", {
    input: reason ? { id, reason } : { id },
  });
}

/**
 * Sends a signal the program accepts (`wake` resumes one waiting for a person or a window) through
 * the `programs.signal` action; the reason goes to the audit log.
 */
export function signalProgram(id: string, name: string, reason?: string): Promise<ProgramView> {
  return api.post<ProgramView>("/v1/actions/programs.signal", {
    input: reason ? { id, name, reason } : { id, name },
  });
}

/** A program and its timeline, or none for the subject. */
export interface Snapshot {
  program: ProgramView | null;
  events: ProgramEvent[];
}

/** Reads a program by id, or the newest one acting on `subject`. */
export async function loadProgram(program?: string, subject?: string): Promise<Snapshot> {
  let view: ProgramView | undefined;
  if (program) {
    view = await api.get<ProgramView>(`/v1/programs/${encodeURIComponent(program)}`);
  } else if (subject) {
    const list = await api.get<ProgramView[]>(
      `/v1/programs?subject=${encodeURIComponent(subject)}&limit=1`,
    );
    view = list[0];
  }
  if (!view) return { program: null, events: [] };
  const events = await api.get<ProgramEvent[]>(
    `/v1/programs/${encodeURIComponent(view.id)}/events`,
  );
  return { program: view, events };
}

/** The live timeline of a program (by id) or of the newest one acting on a subject. */
export function ProgramTimeline(props: { program?: string; subject?: string }) {
  const [snapshot, { refetch }] = useLiveQuery(
    () => loadProgram(props.program, props.subject),
    () => {
      const workspace = me()?.workspace?.id;
      return workspace ? [topicFor(workspace)] : [];
    },
  );
  const [busy, setBusy] = createSignal(false);

  const cancel = async (id: string) => {
    setBusy(true);
    try {
      await cancelProgram(id);
      toast("Cancel sent", { description: "The operation stops at its next step." });
      refetch();
    } catch (error) {
      toast("Could not cancel", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  const wake = async (id: string) => {
    setBusy(true);
    try {
      await signalProgram(id, "wake", "resumed from the console");
      toast("Resumed", { description: "The operation goes on with its next step." });
      refetch();
    } catch (error) {
      toast("Could not resume", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <section aria-label="Operation" class="space-y-3">
      <Loaded resource={snapshot} subject="this operation">
        {(s) => (
          <Show
            when={s().program}
            fallback={<p class="text-sm text-muted-foreground">No operation has run yet.</p>}
          >
            {(program) => (
              <>
                <div class="flex flex-wrap items-center gap-2">
                  <span class="font-medium">{kindLabel(program().kind)}</span>
                  <span class="font-mono text-xs text-muted-foreground">{program().kind}</span>
                  <StatusChip domain="program" state={program().status} />
                  <Show when={waiting(program())}>
                    {(why) => <span class="text-sm text-muted-foreground">{why()}</span>}
                  </Show>
                  <div class="ml-auto flex gap-2">
                    <Show when={wakeable(program())}>
                      <Button
                        variant="secondary"
                        loading={busy()}
                        onClick={() => void wake(program().id)}
                      >
                        Resume now
                      </Button>
                    </Show>
                    <Show when={!ended(program().status) && program().signals.includes("cancel")}>
                      <Button
                        variant="secondary"
                        loading={busy()}
                        onClick={() => void cancel(program().id)}
                      >
                        Cancel
                      </Button>
                    </Show>
                  </div>
                </div>
                <ol class="space-y-2" aria-label="Steps">
                  <For each={steps(s().events, program())}>
                    {(step) => (
                      <li class="rounded-md border border-border px-3 py-2">
                        <div class="flex flex-wrap items-center gap-2">
                          <span class="text-sm font-medium" title={step.label}>
                            {words(step.label)}
                          </span>
                          <Show
                            when={step.state === "active" && program().status === "waiting"}
                            fallback={<StatusChip domain="step" state={step.state} />}
                          >
                            {/* The step it stopped at waits with the program; it is not running. */}
                            <StatusChip domain="program" state="waiting" />
                          </Show>
                          <Show when={step.overdue}>
                            <StatusChip tone="warning" label="Overdue" />
                          </Show>
                          <Show when={step.attempts > 1}>
                            <span class="text-xs text-muted-foreground">
                              {step.attempts} attempts
                            </span>
                          </Show>
                          <span class="ml-auto text-xs tabular-nums text-muted-foreground">
                            {formatDateTime(step.started)}
                            <Show when={step.ended}>{(end) => ` – ${formatDateTime(end())}`}</Show>
                          </span>
                        </div>
                        <Show when={step.error}>
                          {(error) => <p class="mt-1 text-sm text-muted-foreground">{error()}</p>}
                        </Show>
                      </li>
                    )}
                  </For>
                </ol>
              </>
            )}
          </Show>
        )}
      </Loaded>
    </section>
  );
}
