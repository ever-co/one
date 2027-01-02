import { api, idempotencyKey, problemMessage, type ResourceRef } from "@ever-one/plugin-sdk";
import { Alert, Button, CopyAsCli, Dialog, Field, Input, Switch, toast } from "@ever-one/ui";
import { createEffect, createMemo, createSignal, on, Show } from "solid-js";
import { MAX_TIMEOUT_S, runBody, runCli, type Started } from "./model";

/**
 * Runs a command once in a resource's current release (`jobs.run`). The line is split into
 * arguments the way a shell splits words, and no shell runs it. Optionally in one of its
 * processes, with a timeout, or inside a replica that is up (`exec`).
 */
export function RunDialog(props: {
  resource: ResourceRef;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onStarted: () => void;
}) {
  const [line, setLine] = createSignal("");
  const [process, setProcess] = createSignal("");
  const [timeout, setTimeoutText] = createSignal("");
  const [inReplica, setInReplica] = createSignal(false);
  const [tried, setTried] = createSignal(false);
  const [refused, setRefused] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);

  const body = createMemo(() =>
    runBody({
      line: line(),
      process: process(),
      timeout: timeout(),
      inReplica: inReplica(),
    }),
  );
  const wrong = (field: "line" | "timeout") => {
    const b = body();
    return tried() && !b.ok && b.field === field ? b.why : null;
  };
  const cli = () => {
    const b = body();
    return b.ok ? runCli(props.resource.id, b.body) : null;
  };

  // What the form holds is one request: sent again after a lost answer, it finds the run it
  // started. A change to it, and a run that started, make the next one a new request.
  let key = idempotencyKey();
  createEffect(
    on(
      body,
      () => {
        key = idempotencyKey();
        setRefused(null);
      },
      { defer: true },
    ),
  );

  const submit = async (event: Event) => {
    event.preventDefault();
    setTried(true);
    const b = body();
    if (!b.ok || busy()) return;
    setBusy(true);
    setRefused(null);
    try {
      await api.post<Started>(`/v1/jobs/resources/${encodeURIComponent(props.resource.id)}/run`, {
        ...b.body,
        key,
      });
      key = idempotencyKey();
      toast("Run started", {
        description: "It is at the top of the runs, and its output shows there once it has ended.",
        tone: "success",
      });
      setLine("");
      setTried(false);
      props.onOpenChange(false);
      props.onStarted();
    } catch (error) {
      setRefused(problemMessage(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={props.onOpenChange}
      title="Run a command"
      description={`Once, in the current release of ${props.resource.name} in ${props.resource.environment}, with its image, variables, secrets and volumes.`}
      footer={
        <>
          <Button variant="ghost" onClick={() => props.onOpenChange(false)}>
            Cancel
          </Button>
          <Button type="submit" form="jobs-run" loading={busy()}>
            Run
          </Button>
        </>
      }
    >
      <form id="jobs-run" class="space-y-4" onSubmit={(event) => void submit(event)} novalidate>
        <Field
          label="Command"
          for="jobs-run-command"
          hint="Arguments are separated by spaces; quotes keep spaces inside one. No shell runs it."
          error={wrong("line")}
        >
          <Input
            id="jobs-run-command"
            class="font-mono"
            placeholder="bin/rails db:migrate"
            autocomplete="off"
            autocapitalize="off"
            spellcheck={false}
            value={line()}
            onInput={(event) => setLine(event.currentTarget.value)}
          />
        </Field>
        <div class="grid gap-4 sm:grid-cols-2">
          <Field
            label="Process (optional)"
            for="jobs-run-process"
            hint="The resource's first one when empty."
          >
            <Input
              id="jobs-run-process"
              autocomplete="off"
              autocapitalize="off"
              spellcheck={false}
              value={process()}
              onInput={(event) => setProcess(event.currentTarget.value)}
            />
          </Field>
          <Field
            label="Timeout in seconds (optional)"
            for="jobs-run-timeout"
            hint={`An hour when empty, ${MAX_TIMEOUT_S} at most.`}
            error={wrong("timeout")}
          >
            <Input
              id="jobs-run-timeout"
              inputMode="numeric"
              autocomplete="off"
              value={timeout()}
              onInput={(event) => setTimeoutText(event.currentTarget.value)}
            />
          </Field>
        </div>
        <div class="space-y-1">
          <Switch
            label="Run it inside a replica that is up"
            checked={inReplica()}
            onChange={setInReplica}
          />
          <p class="text-xs text-muted-foreground">
            {inReplica()
              ? "It shares the replica's memory and files."
              : "It gets a container of its own, which is removed when it ends."}
          </p>
        </div>
        <Show when={refused()}>{(why) => <Alert tone="danger">{why()}</Alert>}</Show>
        <Show when={cli()}>{(command) => <CopyAsCli command={command()} />}</Show>
      </form>
    </Dialog>
  );
}
