/**
 * Pieces the accounts screens share: the kinds a credential reads, the read-only note, the
 * disconnect confirmation, and where the keyboard's focus goes after a step.
 */
import { Badge, Button, ConfirmByName, FileDrop, Label, Textarea, toast } from "@ever-one/ui";
import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { accounts, say } from "./api";
import { type Connection, kindWords } from "./model";

/** How often a "3 minutes ago" moves on while its screen stays open. */
const TICK_MS = 30_000;

/**
 * The time now, for a "3 minutes ago": it moves on every `TICK_MS` while the caller is drawn, and
 * when `touch` is called (after a read, so a time just read is never ahead of it).
 */
export function useNow() {
  const [now, setNow] = createSignal(Date.now());
  const tick = setInterval(() => setNow(Date.now()), TICK_MS);
  onCleanup(() => clearInterval(tick));
  return [now, () => setNow(Date.now())] as const;
}

/**
 * Moves the keyboard's focus once the screen has drawn its new step, to the first element the
 * first matching selector finds: the control that had it (a chosen provider's button, a button the
 * kit disables while it waits) is gone or lost it.
 */
export const focusSoon = (...selectors: string[]) =>
  queueMicrotask(() => {
    for (const selector of selectors) {
      const found = document.querySelector<HTMLElement>(selector);
      if (found) {
        found.focus();
        return;
      }
    }
  });

/** What the credential reads, and what it was refused: words, never the colour alone. */
export function KindChips(props: { readable: string[]; missing: string[] }) {
  return (
    <div class="flex flex-wrap gap-1.5">
      <ul class="contents" aria-label="It reads">
        <For each={props.readable}>
          {(kind) => (
            <li>
              <Badge tone="success">{kindWords(kind)}</Badge>
            </li>
          )}
        </For>
      </ul>
      <Show when={props.missing.length > 0}>
        <ul class="contents" aria-label="It may not read">
          <For each={props.missing}>
            {(kind) => (
              <li>
                <Badge tone="neutral">
                  <span class="line-through decoration-1">{kindWords(kind)}</span>
                  <span class="sr-only"> (not readable)</span>
                </Badge>
              </li>
            )}
          </For>
        </ul>
      </Show>
    </div>
  );
}

/**
 * A secret that spans lines (a private key): typed or pasted into a text area, read from a file,
 * then shown only as how many lines it holds, unless the person asks to see it. Pasted, dropped or
 * read from a file, it is hidden at once; typed, once the field is left. The value lives in the
 * caller's state, as any field's does.
 */
export function SecretText(props: {
  id: string;
  /** Its label: "Private key". */
  label: string;
  value: string;
  onValue: (value: string) => void;
  /** What a file holding it is, for the file chooser: "a private key file". */
  file: string;
  placeholder?: string;
  invalid?: boolean;
  describedBy?: string;
  onError?: (message: string) => void;
}) {
  const [shown, setShown] = createSignal(false);
  const [typing, setTyping] = createSignal(false);
  // Cleared (the dialog reset, "Clear"), it starts hidden again.
  createEffect(() => {
    if (props.value === "") {
      setShown(false);
      setTyping(false);
    }
  });
  const hidden = () => props.value !== "" && !shown() && !typing();
  const lines = () => props.value.replace(/\n+$/, "").split("\n").length;
  const what = () => props.label.toLowerCase();
  const toggleId = () => `${props.id}-show`;
  // Pressed while the value is in sight, typed or shown on request; pressed again, it hides it, and
  // the focus stays on the toggle as the text area leaves.
  const toggle = () => {
    if (hidden()) {
      setShown(true);
      return;
    }
    setShown(false);
    setTyping(false);
    focusSoon(`#${toggleId()}`);
  };
  const take = (value: string, pasted: boolean) => {
    setTyping(!pasted);
    props.onValue(value);
    // The text area is replaced by the summary: the focus goes to the toggle beside it.
    if (pasted && !shown()) focusSoon(`#${toggleId()}`);
  };
  return (
    <div>
      <Show
        when={hidden()}
        fallback={
          <>
            <Label for={props.id}>{props.label}</Label>
            <Textarea
              id={props.id}
              class="font-mono text-xs"
              value={props.value}
              placeholder={props.placeholder}
              autocomplete="off"
              spellcheck={false}
              aria-invalid={props.invalid ? "true" : undefined}
              aria-describedby={props.describedBy}
              onInput={(e) => {
                const kind = (e as InputEvent).inputType ?? "";
                take(
                  e.currentTarget.value,
                  kind === "insertFromPaste" || kind === "insertFromDrop",
                );
              }}
              onBlur={() => setTyping(false)}
            />
          </>
        }
      >
        <fieldset aria-describedby={props.describedBy} class="m-0 min-w-0 border-0 p-0">
          <legend class="mb-2 block p-0 text-xs font-medium text-foreground">{props.label}</legend>
          {/* Marked as the other fields are when a refusal marks them, and said in words, as a
              summary cannot be `aria-invalid`. */}
          <p
            data-invalid={props.invalid ? "true" : undefined}
            class="rounded-lg border border-input bg-card px-4 py-2 text-sm text-muted-foreground data-[invalid=true]:border-destructive/50"
          >
            {props.label} loaded: {lines()} {lines() === 1 ? "line" : "lines"}, hidden.
            <Show when={props.invalid}> Show it to check it.</Show>
          </p>
        </fieldset>
      </Show>
      <Show when={props.value !== ""}>
        <div class="mt-1 flex flex-wrap gap-2">
          <Button
            id={toggleId()}
            variant="ghost"
            size="sm"
            aria-pressed={hidden() ? "false" : "true"}
            // While the key is in sight, a pointer leaves the text area's focus where it is until
            // the click: leaving it would hide a typed value first, and the click would show it
            // again. Hidden, there is no such focus to keep, so the press focuses the toggle as any
            // button's does.
            onMouseDown={(e) => {
              if (!hidden()) e.preventDefault();
            }}
            onClick={toggle}
          >
            Show the {what()}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            onClick={() => {
              props.onValue("");
              focusSoon(`#${props.id}`);
            }}
          >
            Clear the {what()}
          </Button>
        </div>
      </Show>
      <FileDrop
        class="mt-2"
        what={props.file}
        onText={(text) => take(text, true)}
        onError={props.onError}
      />
    </div>
  );
}

/** The promise every connection keeps, said where a person acts on one. */
export const READ_ONLY = "Read-only: nothing at the provider is changed.";

/**
 * Disconnecting, after the person types the connection's name: the credential is erased; what
 * was found, adopted or imported stays. `onDone` runs once it is disconnected.
 */
export function Disconnect(props: {
  connection: Connection | null;
  onOpenChange: (open: boolean) => void;
  onDone: () => void;
}) {
  const name = () => props.connection?.name || props.connection?.id || "";
  return (
    <ConfirmByName
      open={props.connection !== null}
      onOpenChange={props.onOpenChange}
      title={`Disconnect ${name()}?`}
      name={name()}
      confirmLabel="Disconnect"
      cli={props.connection ? `ever-one accounts disconnect ${props.connection.id}` : undefined}
      onConfirm={async () => {
        const c = props.connection;
        if (!c) return false;
        try {
          const { erased } = await accounts.disconnect(c.id);
          toast(`Disconnected ${name()}`, {
            tone: erased ? "success" : "info",
            description: erased
              ? "Its credential is erased. What was found, adopted or imported stays."
              : "The credential could not be erased everywhere yet: it is retried each day. What was found, adopted or imported stays.",
          });
          props.onDone();
          return true;
        } catch (e) {
          toast("Not disconnected", { tone: "danger", description: say(e) });
          return false;
        }
      }}
    >
      <p class="text-sm text-muted-foreground">
        One erases the credential and stops scanning the account. Nothing at the provider changes,
        and what was found, adopted or imported from it stays.
      </p>
    </ConfirmByName>
  );
}
