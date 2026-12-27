import { createEffect, createSignal, createUniqueId, type JSX, Show } from "solid-js";
import { Button } from "./button";
import { CopyAsCli } from "./copy";
import { Dialog } from "./overlays";
import { Input, Label } from "./primitives";

/**
 * The confirmation for an action that removes something (spec 046 decision 13a): the person types
 * the thing's name before the button works, so a slip of the mouse deletes nothing. `children` say
 * what happens and what can be undone. `onConfirm` does the work; the dialog closes when it
 * resolves, and stays open when it resolves `false` (the caller has shown why it failed).
 */
export function ConfirmByName(props: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** "Delete web?" */
  title: string;
  /** The exact text to type. */
  name: string;
  /** What happens, in a sentence or two. */
  children?: JSX.Element;
  /** The button's text (default "Delete"). */
  confirmLabel?: string;
  onConfirm: () => Promise<boolean | undefined> | boolean | undefined;
  /** The same action as a command, shown under the form. */
  cli?: string;
}) {
  const id = createUniqueId();
  const [typed, setTyped] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const matches = () => typed().trim() === props.name;

  // Each opening starts empty: a name typed for the last thing confirms nothing now.
  createEffect(() => {
    if (props.open) setTyped("");
  });

  const confirm = async () => {
    if (!matches() || busy()) return;
    setBusy(true);
    try {
      if ((await props.onConfirm()) !== false) props.onOpenChange(false);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog open={props.open} onOpenChange={props.onOpenChange} title={props.title}>
      <form
        class="space-y-4"
        onSubmit={(event) => {
          event.preventDefault();
          void confirm();
        }}
      >
        <Show when={props.children}>
          <div class="space-y-2 text-sm text-muted-foreground">{props.children}</div>
        </Show>
        <div>
          <Label for={id}>
            Type <span class="font-mono font-semibold">{props.name}</span> to confirm
          </Label>
          <Input
            id={id}
            value={typed()}
            autocomplete="off"
            autocapitalize="off"
            spellcheck={false}
            onInput={(event) => setTyped(event.currentTarget.value)}
          />
        </div>
        <Show when={props.cli}>{(command) => <CopyAsCli command={command()} />}</Show>
        <div class="flex justify-end gap-3">
          <Button variant="ghost" onClick={() => props.onOpenChange(false)}>
            Cancel
          </Button>
          <Button type="submit" variant="destructive" disabled={!matches()} loading={busy()}>
            {props.confirmLabel ?? "Delete"}
          </Button>
        </div>
      </form>
    </Dialog>
  );
}
