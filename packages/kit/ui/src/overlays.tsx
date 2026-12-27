import { Dialog as KDialog } from "@kobalte/core/dialog";
import { DropdownMenu as KMenu } from "@kobalte/core/dropdown-menu";
import { Tabs as KTabs } from "@kobalte/core/tabs";
import { Tooltip as KTooltip } from "@kobalte/core/tooltip";
import X from "lucide-solid/icons/x";
import { type JSX, Show } from "solid-js";
import { cn } from "./cn";
import { returnFocus } from "./return-focus";

// ── Dialog ──────────────────────────────────────────────────────────────────

export function Dialog(props: {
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
        <KDialog.Overlay class="fixed inset-0 z-50 bg-black/50 data-[expanded]:animate-in data-[expanded]:fade-in-0 dark:bg-black/70" />
        {/* On a phone a dialog fills the screen and scrolls, its buttons stay in reach at the bottom. */}
        <div class="fixed inset-0 z-50 flex items-stretch justify-center sm:items-center sm:p-4">
          <KDialog.Content
            onOpenAutoFocus={focus.onOpenAutoFocus}
            onCloseAutoFocus={focus.onCloseAutoFocus}
            class={cn(
              "h-dvh w-full max-w-lg overflow-y-auto border-border bg-surface p-6 text-foreground shadow-xl data-[expanded]:animate-in data-[expanded]:zoom-in-95 sm:h-auto sm:max-h-[calc(100dvh-2rem)] sm:rounded-lg sm:border",
              props.class,
            )}
          >
            <div class="flex items-start justify-between gap-4">
              <div>
                <KDialog.Title class="text-lg font-semibold">{props.title}</KDialog.Title>
                <Show when={props.description}>
                  <KDialog.Description class="mt-1 text-sm text-muted-foreground">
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
            <div class="mt-4">{props.children}</div>
            <Show when={props.footer}>
              <div class="sticky -bottom-6 -mx-6 mt-6 flex flex-wrap justify-end gap-3 border-t border-border bg-surface px-6 py-4 sm:static sm:mx-0 sm:border-0 sm:p-0">
                {props.footer}
              </div>
            </Show>
          </KDialog.Content>
        </div>
      </KDialog.Portal>
    </KDialog>
  );
}

// ── Dropdown menu ───────────────────────────────────────────────────────────

export interface MenuItem {
  label: string;
  onSelect?: () => void;
  href?: string;
  icon?: JSX.Element;
  danger?: boolean;
  separatorBefore?: boolean;
}

export function DropdownMenu(props: {
  trigger: JSX.Element;
  items: MenuItem[];
  triggerClass?: string;
  placement?: "bottom-start" | "bottom-end" | "top-start" | "top-end";
  label?: string;
}) {
  return (
    <KMenu placement={props.placement ?? "bottom-end"}>
      <KMenu.Trigger class={props.triggerClass} aria-label={props.label}>
        {props.trigger}
      </KMenu.Trigger>
      <KMenu.Portal>
        <KMenu.Content class="z-50 min-w-44 rounded-lg border border-border bg-popover p-1 text-popover-foreground shadow-lg outline-none">
          {props.items.map((item) => (
            <>
              <Show when={item.separatorBefore}>
                <KMenu.Separator class="my-1 h-px bg-border" />
              </Show>
              <KMenu.Item
                class={cn(
                  "flex cursor-pointer items-center gap-2 rounded-sm px-2 py-1.5 text-sm outline-none data-[highlighted]:bg-surface-secondary",
                  item.danger && "text-destructive",
                )}
                onSelect={() => {
                  if (item.href) window.location.assign(item.href);
                  item.onSelect?.();
                }}
              >
                {item.icon}
                {item.label}
              </KMenu.Item>
            </>
          ))}
        </KMenu.Content>
      </KMenu.Portal>
    </KMenu>
  );
}

// ── Tooltip ─────────────────────────────────────────────────────────────────

export function Tooltip(props: {
  content: string;
  children: JSX.Element;
  placement?: "top" | "right" | "bottom" | "left";
}) {
  return (
    <KTooltip placement={props.placement ?? "top"} openDelay={300}>
      <KTooltip.Trigger as="span" class="inline-flex">
        {props.children}
      </KTooltip.Trigger>
      <KTooltip.Portal>
        <KTooltip.Content class="z-50 rounded-sm bg-gray-900 px-2 py-1 text-xs text-white dark:bg-gray-100 dark:text-gray-900">
          {props.content}
        </KTooltip.Content>
      </KTooltip.Portal>
    </KTooltip>
  );
}

// ── Tabs ────────────────────────────────────────────────────────────────────

export function Tabs(props: {
  value: string;
  onChange: (value: string) => void;
  tabs: { value: string; label: string }[];
  children?: JSX.Element;
  segmented?: boolean;
}) {
  return (
    <KTabs value={props.value} onChange={props.onChange}>
      {/* On a phone the tabs stay on one line and scroll sideways. */}
      <KTabs.List
        class={cn(
          "flex max-w-full gap-2 overflow-x-auto sm:flex-wrap",
          props.segmented && "inline-flex flex-nowrap gap-0 rounded-lg bg-surface-secondary p-1",
        )}
      >
        {props.tabs.map((tab) => (
          <KTabs.Trigger
            value={tab.value}
            class={cn(
              "shrink-0 pointer-coarse:min-h-11",
              props.segmented
                ? "rounded-md px-3 py-1 text-xs font-medium text-muted-foreground data-[selected]:bg-background data-[selected]:text-foreground data-[selected]:shadow-sm"
                : "h-8 rounded-lg border border-border bg-card px-3 text-xs font-medium data-[selected]:border-primary data-[selected]:bg-primary data-[selected]:text-white",
            )}
          >
            {tab.label}
          </KTabs.Trigger>
        ))}
      </KTabs.List>
      {props.children}
    </KTabs>
  );
}

export const TabPanel = KTabs.Content;

// ── Switch ──────────────────────────────────────────────────────────────────

/**
 * An on/off switch: a native checkbox with `role="switch"` inside its label, so Tab reaches it,
 * Space flips it, and a click anywhere on the track or the label flips it too, with no handler of
 * its own off the input. Controlled: it shows `checked`, and a flip only asks `onChange`.
 */
export function Switch(props: {
  checked: boolean;
  onChange: (checked: boolean) => void;
  label: string;
  disabled?: boolean;
}) {
  return (
    <label
      class={cn(
        "inline-flex items-center gap-2",
        props.disabled ? "cursor-not-allowed opacity-50" : "cursor-pointer",
      )}
    >
      <input
        type="checkbox"
        // biome-ignore lint/a11y/useAriaPropsForRole: a native checkbox's state is its `checked`; ARIA in HTML forbids `aria-checked` beside it
        role="switch"
        class="peer sr-only"
        checked={props.checked}
        disabled={props.disabled}
        onChange={(event) => {
          const next = event.currentTarget.checked;
          // The page decides: until `checked` changes, the switch keeps showing what it was.
          event.currentTarget.checked = props.checked;
          props.onChange(next);
        }}
      />
      <span
        aria-hidden="true"
        class={cn(
          "inline-flex h-5 w-9 shrink-0 items-center rounded-full px-0.5 transition-colors peer-focus-visible:ring-2 peer-focus-visible:ring-ring",
          props.checked ? "bg-primary" : "bg-gray-300 dark:bg-gray-600",
        )}
      >
        <span
          class={cn(
            "h-3.5 w-3.5 rounded-full bg-white shadow transition-transform",
            props.checked && "translate-x-4",
          )}
        />
      </span>
      <span class="text-sm">{props.label}</span>
    </label>
  );
}
