import { Dialog as KDialog } from "@kobalte/core/dialog";
import X from "lucide-solid/icons/x";
import { type JSX, Show } from "solid-js";
import { cn } from "./cn";
import { returnFocus } from "./return-focus";

/**
 * A panel that slides in from the right: the detail of one row, without leaving the list. A modal
 * dialog underneath (focus trap, Escape, outside click), with the same props as `Dialog`.
 *
 * Its own module, so it ships with the pages that use it rather than with the shell's overlays.
 */
export function Sheet(props: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  description?: string;
  children?: JSX.Element;
  footer?: JSX.Element;
  class?: string;
}) {
  const focus = returnFocus();
  return (
    <KDialog open={props.open} onOpenChange={props.onOpenChange}>
      <KDialog.Portal>
        <KDialog.Overlay class="fixed inset-0 z-50 bg-black/40 data-[expanded]:animate-in data-[expanded]:fade-in-0 dark:bg-black/60" />
        <div class="fixed inset-y-0 right-0 z-50 flex w-full max-w-2xl">
          <KDialog.Content
            onOpenAutoFocus={focus.onOpenAutoFocus}
            onCloseAutoFocus={focus.onCloseAutoFocus}
            class={cn(
              "flex h-full w-full flex-col border-l border-border bg-surface text-foreground shadow-xl data-[expanded]:animate-in data-[expanded]:slide-in-from-right",
              props.class,
            )}
          >
            <div class="flex items-start justify-between gap-4 border-b border-border p-5">
              <div class="min-w-0">
                <KDialog.Title class="truncate text-lg font-semibold">{props.title}</KDialog.Title>
                <Show when={props.description}>
                  <KDialog.Description class="mt-1 text-sm break-all text-muted-foreground">
                    {props.description}
                  </KDialog.Description>
                </Show>
              </div>
              <KDialog.CloseButton
                class="rounded-md p-1 text-muted-foreground hover:bg-surface-secondary"
                aria-label="Close"
              >
                <X class="h-4 w-4" />
              </KDialog.CloseButton>
            </div>
            <div class="min-h-0 flex-1 overflow-y-auto p-5">{props.children}</div>
            <Show when={props.footer}>
              <div class="flex justify-end gap-3 border-t border-border p-4">{props.footer}</div>
            </Show>
          </KDialog.Content>
        </div>
      </KDialog.Portal>
    </KDialog>
  );
}
