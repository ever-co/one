import { problemMessage } from "@ever-one/plugin-sdk";
import { Button, Dialog, Field, Input, toast } from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import Copy from "lucide-solid/icons/copy";
import { createSignal, Show } from "solid-js";

// ── copying a value into the identity provider or DNS ───────────────────────

/** A read-only value with a Copy button: the redirect URI, a TXT record's name or value. */
export function CopyField(props: { id: string; label: string; value: string; hint?: string }) {
  const [copied, setCopied] = createSignal(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(props.value);
      setCopied(true);
    } catch {
      toast("Could not copy", {
        description: "Select the value and copy it by hand.",
        tone: "danger",
      });
    }
  };
  return (
    <Field label={props.label} for={props.id} hint={props.hint}>
      <div class="flex gap-2">
        <Input
          id={props.id}
          readOnly
          class="font-mono text-xs"
          value={props.value}
          onFocus={(e) => e.currentTarget.select()}
        />
        <Button variant="secondary" onClick={() => void copy()}>
          <Show when={copied()} fallback={<Copy class="h-4 w-4" />}>
            <Check class="h-4 w-4" />
          </Show>
          {copied() ? "Copied" : "Copy"}
          <span class="sr-only"> {props.label}</span>
        </Button>
      </div>
    </Field>
  );
}

// ── confirmations ───────────────────────────────────────────────────────────

export interface Confirmation {
  title: string;
  description: string;
  action: string;
  destructive?: boolean;
  run: () => Promise<unknown>;
  failure: string;
}

/** Enforcing, unlinking, removing and deleting ask first. */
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
    />
  );
}

/** Runs a change and says how it went; `true` when it worked. */
export async function act(failure: string, run: () => Promise<unknown>): Promise<boolean> {
  try {
    await run();
    return true;
  } catch (error) {
    toast(failure, { description: problemMessage(error), tone: "danger" });
    return false;
  }
}
