import { A, problemMessage } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, toast } from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import Copy from "lucide-solid/icons/copy";
import { createSignal, type JSX, Show } from "solid-js";
import { type Install, refusal } from "./model";

// ── confirmations ───────────────────────────────────────────────────────────

export interface Confirmation {
  title: string;
  description: string;
  details?: JSX.Element;
  action: string;
  destructive?: boolean;
  run: () => Promise<unknown>;
  failure: string;
}

/** Remove, rotate and disconnect ask first. */
export function ConfirmDialog(props: { confirmation: Confirmation; onClose: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const run = async () => {
    setBusy(true);
    try {
      await props.confirmation.run();
      props.onClose();
    } catch (error) {
      toast(props.confirmation.failure, { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={props.confirmation.title}
      description={props.confirmation.description}
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Cancel
          </Button>
          <Button
            variant={props.confirmation.destructive ? "destructive" : "default"}
            loading={busy()}
            onClick={() => void run()}
          >
            {props.confirmation.action}
          </Button>
        </>
      }
    >
      {props.confirmation.details}
    </Dialog>
  );
}

// ── why a write was refused ─────────────────────────────────────────────────

/**
 * A refused add or connect, with the way forward: Billing for a plan without servers and clouds
 * (or a paused team), and what to do when this installation has no cloud account.
 */
export function RefusalAlert(props: { error: unknown; title: string; notConfigured?: string }) {
  const why = () => refusal(props.error);
  return (
    <Alert tone="danger" title={props.title}>
      <p class="mt-1">{problemMessage(props.error)}</p>
      <Show when={why() === "billing"}>
        <p class="mt-2">
          <A href="/settings/billing" class="font-medium underline">
            Open Billing
          </A>{" "}
          to change the plan or resume the team.
        </p>
      </Show>
      <Show when={why() === "not-configured" && props.notConfigured}>
        <p class="mt-2">{props.notConfigured}</p>
      </Show>
    </Alert>
  );
}

// ── the token, once ─────────────────────────────────────────────────────────

/** A value to copy whole: a command or a token. Click it to select it all. */
function CopyValue(props: { label: string; hint?: string; value: string }) {
  const [copied, setCopied] = createSignal(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(props.value);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch {
      toast("Could not copy", { description: "Select it and copy it by hand.", tone: "danger" });
    }
  };
  return (
    <div>
      <div class="mb-1.5 flex items-end justify-between gap-3">
        <div class="min-w-0">
          <p class="text-xs font-medium">{props.label}</p>
          <Show when={props.hint}>
            <p class="text-xs text-muted-foreground">{props.hint}</p>
          </Show>
        </div>
        <Button
          size="sm"
          variant="secondary"
          aria-label={`Copy: ${props.label}`}
          onClick={() => void copy()}
        >
          <Show when={copied()} fallback={<Copy class="h-3.5 w-3.5" />}>
            <Check class="h-3.5 w-3.5" />
          </Show>
          {copied() ? "Copied" : "Copy"}
        </Button>
      </div>
      <pre class="max-h-40 select-all overflow-auto whitespace-pre-wrap break-all rounded-md border border-border bg-surface-secondary px-3 py-2 font-mono text-xs">
        {props.value}
      </pre>
    </div>
  );
}

/** A server's agent token and the commands that start the agent with it: shown once. */
export interface Shown {
  title: string;
  kind: string;
  token: string;
  install: Install;
  /** Just added, rather than rotated. */
  created: boolean;
  /** The new server's id, for its page (the SSH path). */
  server?: string;
}

function Commands(props: { shown: Shown }) {
  return (
    <div class="space-y-4">
      <CopyValue
        label="Docker"
        hint="Runs the agent as a container that restarts with the machine."
        value={props.shown.install.docker}
      />
      <CopyValue
        label="Binary"
        hint="With the ever-one binary on the machine; keep it running with your service manager."
        value={props.shown.install.binary}
      />
      <Show when={!props.shown.created}>
        <p class="text-xs text-muted-foreground">
          With Docker, remove the old container first:{" "}
          <code class="font-mono">docker rm -f ever-one-agent</code>
        </p>
      </Show>
      <CopyValue label="Token" value={props.shown.token} />
    </div>
  );
}

/**
 * The token and install commands, shown once: Ever One keeps only the token's hash. The values
 * live in this component only; closing drops them.
 */
export function TokenDialog(props: { shown: Shown; onClose: () => void }) {
  // A new managed or cloud server boots with the agent and this token already.
  const boots = () => props.shown.created && props.shown.kind !== "byo";
  const description = () =>
    boots()
      ? "It is being created now, and starts its agent with this token as it boots."
      : props.shown.created
        ? "Run one of these on the machine to start its agent. The agent connects out to Ever One, so nothing needs to reach the machine."
        : "The old token no longer works. Restart the agent with the new one: run one of these on the machine.";
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={props.shown.title}
      description={description()}
      class="max-w-2xl"
      footer={<Button onClick={() => props.onClose()}>Done</Button>}
    >
      <div class="space-y-4">
        <Alert tone="warning" title="Copy it now. You won't see it again.">
          <p class="mt-1">
            Ever One keeps only a hash of the token. If it is lost, rotate it from the server's
            menu.
          </p>
        </Alert>
        <Show when={props.shown.created && props.shown.kind === "byo" && props.shown.server}>
          {(id) => (
            <p class="text-sm">
              Prefer SSH?{" "}
              <A
                href={`/infrastructure/servers/${encodeURIComponent(id())}`}
                class="font-medium underline"
              >
                Connect it over SSH
              </A>{" "}
              from its page: Ever One installs the engine and the agent for you.
            </p>
          )}
        </Show>
        <Show when={boots()} fallback={<Commands shown={props.shown} />}>
          <p class="text-sm text-muted-foreground">
            It shows as online here once the agent connects, usually within a few minutes. The
            commands below are only needed to run the agent somewhere yourself.
          </p>
          <details class="text-sm">
            <summary class="cursor-pointer font-medium">Install commands and token</summary>
            <div class="mt-3">
              <Commands shown={props.shown} />
            </div>
          </details>
        </Show>
      </div>
    </Dialog>
  );
}
