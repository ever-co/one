import { Button } from "@ever-one/ui";
import { createSignal, For, Show } from "solid-js";
import { type ConsentChoice, chooseConsent, closeConsent, consent } from "./consent";

const CATEGORIES: {
  key: keyof ConsentChoice | "necessary";
  label: string;
  description: string;
}[] = [
  {
    key: "necessary",
    label: "Necessary",
    description: "Keeps you signed in and protects your session. Always on.",
  },
  {
    key: "preferences",
    label: "Preferences",
    description: "Remembers layout choices on this device, such as a collapsed sidebar.",
  },
  {
    key: "analytics",
    label: "Analytics",
    description:
      "Counts which pages are used, by route only: never what is on them, search terms or who you are.",
  },
];

/**
 * The privacy-choices banner: shown until the person answers the current policy, and again from
 * "Privacy choices" in the account menu or the command palette. Its own chunk.
 */
export function ConsentBanner() {
  const current = consent();
  const [choice, setChoice] = createSignal<ConsentChoice>({
    preferences: current?.preferences ?? false,
    analytics: current?.analytics ?? false,
  });
  const save = (next: ConsentChoice) => chooseConsent(next);
  return (
    <section
      aria-labelledby="one-consent-title"
      class="fixed inset-x-0 bottom-0 z-[55] p-4 sm:left-auto sm:w-full sm:max-w-md"
    >
      <div class="rounded-lg border border-border bg-popover p-5 text-sm text-popover-foreground shadow-xl">
        <h2 id="one-consent-title" class="text-base font-semibold">
          Privacy choices
        </h2>
        <p class="mt-1 text-muted-foreground">
          Ever One stores what signing in needs. Anything else is up to you, and you can change it
          later under Privacy choices in the account menu.
        </p>
        <fieldset class="mt-4 space-y-3">
          <legend class="sr-only">Categories</legend>
          <For each={CATEGORIES}>
            {(category) => {
              const id = `one-consent-${category.key}`;
              const fixed = category.key === "necessary";
              const checked = () => {
                const key = category.key;
                return key === "necessary" ? true : choice()[key];
              };
              return (
                <div class="flex items-start gap-3">
                  <input
                    id={id}
                    type="checkbox"
                    class="mt-0.5 h-4 w-4 accent-primary"
                    checked={checked()}
                    disabled={fixed}
                    aria-describedby={`${id}-description`}
                    onChange={(e) => {
                      const key = category.key;
                      if (key === "necessary") return;
                      const on = e.currentTarget.checked;
                      setChoice((c) => ({ ...c, [key]: on }));
                    }}
                  />
                  <div>
                    <label for={id} class="font-medium">
                      {category.label}
                    </label>
                    <p id={`${id}-description`} class="text-xs text-muted-foreground">
                      {category.description}
                    </p>
                  </div>
                </div>
              );
            }}
          </For>
        </fieldset>
        <div class="mt-5 flex flex-wrap items-center justify-end gap-2">
          <Show when={current}>
            <Button variant="ghost" size="sm" class="mr-auto" onClick={() => closeConsent()}>
              Cancel
            </Button>
          </Show>
          <Button
            variant="secondary"
            size="sm"
            onClick={() => save({ preferences: false, analytics: false })}
          >
            Necessary only
          </Button>
          <Button variant="secondary" size="sm" onClick={() => save(choice())}>
            Save choices
          </Button>
          <Button size="sm" onClick={() => save({ preferences: true, analytics: true })}>
            Accept all
          </Button>
        </div>
      </div>
    </section>
  );
}
