import { createSignal, For, Show } from "solid-js";
import { Portal } from "solid-js/web";
import { cn } from "./cn";

export type ToastTone = "info" | "success" | "danger";

interface ToastItem {
  id: number;
  title: string;
  description?: string;
  tone: ToastTone;
}

const [toasts, setToasts] = createSignal<ToastItem[]>([]);
let next = 0;

/** Shows a toast for a few seconds. */
export function toast(title: string, options: { description?: string; tone?: ToastTone } = {}) {
  const id = ++next;
  setToasts((all) => [
    ...all,
    { id, title, description: options.description, tone: options.tone ?? "info" },
  ]);
  setTimeout(() => setToasts((all) => all.filter((t) => t.id !== id)), 4500);
}

/** Mount once in the shell. */
export function Toaster() {
  return (
    <Portal>
      <div
        class="pointer-events-none fixed right-4 bottom-4 z-[60] flex w-80 flex-col gap-2"
        aria-live="polite"
      >
        <For each={toasts()}>
          {(item) => (
            <div
              class={cn(
                "pointer-events-auto rounded-lg border px-4 py-3 text-sm shadow-lg",
                "border-[#e2e8f0] bg-[#f8fafc] text-[#0f172a] dark:border-[#334155] dark:bg-[#0f172a] dark:text-[#e2e8f0]",
                item.tone === "danger" && "border-destructive/40",
              )}
            >
              <p class={cn("font-medium", item.tone === "danger" && "text-destructive")}>
                {item.title}
              </p>
              <Show when={item.description}>
                <p class="mt-0.5 text-xs text-muted-foreground">{item.description}</p>
              </Show>
            </div>
          )}
        </For>
      </div>
    </Portal>
  );
}
