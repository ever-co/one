import Sparkles from "lucide-solid/icons/sparkles";
import X from "lucide-solid/icons/x";
import { createSignal, Show } from "solid-js";

/**
 * "Beta feature now available", above the page while flag `show-beta-feature` is on (the shell
 * decides; this chunk loads only then). Dismissed for the rest of the visit.
 */
export function BetaBanner() {
  const [dismissed, setDismissed] = createSignal(false);
  return (
    <Show when={!dismissed()}>
      <div
        role="status"
        class="mb-6 flex items-center justify-between gap-3 rounded-lg border border-primary/20 bg-primary/5 px-4 py-2 text-sm"
      >
        <span class="flex items-center gap-2">
          <Sparkles class="h-4 w-4 text-primary" aria-hidden="true" />
          Beta feature now available
        </span>
        <button
          type="button"
          class="rounded-md p-1 text-muted-foreground hover:bg-surface-secondary"
          aria-label="Dismiss"
          onClick={() => setDismissed(true)}
        >
          <X class="h-4 w-4" />
        </button>
      </div>
    </Show>
  );
}
