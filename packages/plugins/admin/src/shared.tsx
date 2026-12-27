import { problemMessage } from "@ever-one/plugin-sdk";
import { Button, Dialog, Field, Input, toast } from "@ever-one/ui";
import Check from "lucide-solid/icons/check";
import Copy from "lucide-solid/icons/copy";
import SearchIcon from "lucide-solid/icons/search";
import { createSignal, type JSX, Show } from "solid-js";
import { needsStepUp } from "./model";

/** What every tab gets: a way back to the code prompt when the server asks for a step-up. */
export interface TabProps {
  stepUp: () => void;
  /** The viewer's staff scopes (some controls inside a tab need more than the tab does). */
  scopes: readonly string[];
}

/** Wraps a staff request: a "step-up required" refusal sends the page back to the code prompt. */
export function guarded(stepUp: () => void) {
  return <T,>(promise: Promise<T>): Promise<T> =>
    promise.catch((error: unknown) => {
      if (needsStepUp(error)) stepUp();
      throw error;
    });
}

/** Runs a staff change with a toast for its outcome; `true` when it went through. */
export async function act(
  run: () => Promise<unknown>,
  messages: { done: string; failed: string },
): Promise<boolean> {
  try {
    await run();
    toast(messages.done, { tone: "success" });
    return true;
  } catch (error) {
    toast(messages.failed, { description: problemMessage(error), tone: "danger" });
    return false;
  }
}

/** A search box that searches on submit (every staff search is audited, so not per keystroke). */
export function SearchForm(props: {
  label: string;
  placeholder: string;
  onSearch: (q: string) => void;
  children?: JSX.Element;
}) {
  const [draft, setDraft] = createSignal("");
  return (
    <search>
      <form
        class="mb-4 flex flex-wrap items-center gap-2"
        onSubmit={(e) => {
          e.preventDefault();
          props.onSearch(draft().trim());
        }}
      >
        <Input
          type="search"
          class="max-w-sm"
          aria-label={props.label}
          placeholder={props.placeholder}
          value={draft()}
          onInput={(e) => setDraft(e.currentTarget.value)}
        />
        {props.children}
        <Button type="submit" variant="secondary">
          <SearchIcon class="h-4 w-4" /> Search
        </Button>
      </form>
    </search>
  );
}

/** A read-only value with a copy button. */
export function CopyField(props: { id: string; label: string; value: string; copy?: string }) {
  const [copied, setCopied] = createSignal(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(props.copy ?? props.value);
      setCopied(true);
      setTimeout(() => setCopied(false), 2000);
    } catch {
      toast("Could not copy", {
        description: "Select the text and copy it by hand.",
        tone: "danger",
      });
    }
  };
  return (
    <Field label={props.label} for={props.id}>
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
        </Button>
      </div>
    </Field>
  );
}

export interface Confirmation {
  title: string;
  description: string;
  action: string;
  run: () => Promise<boolean>;
}

/** Removing staff or a flag asks first. */
export function ConfirmDialog(props: { confirmation: Confirmation; onClose: () => void }) {
  const [busy, setBusy] = createSignal(false);
  const confirm = async () => {
    setBusy(true);
    const ok = await props.confirmation.run();
    setBusy(false);
    if (ok) props.onClose();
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
          <Button variant="destructive" loading={busy()} onClick={() => void confirm()}>
            {props.confirmation.action}
          </Button>
        </>
      }
    />
  );
}

/** A date for a table cell, in the viewer's locale; "—" when absent. */
export function day(iso: string | null | undefined): string {
  return iso ? new Date(iso).toLocaleDateString() : "—";
}
