import { cva, type VariantProps } from "class-variance-authority";
import { type JSX, Show, splitProps } from "solid-js";
import { cn } from "./cn";
import { Spinner } from "./primitives";

/**
 * Buttons follow the Ever Works platform: the primary action is black on white (and #ededed on
 * black in dark mode), not blue. Blue (`brand`) is for the sign-in submit and similar.
 */
export const buttonVariants = cva(
  "inline-flex items-center justify-center gap-2 whitespace-nowrap rounded-md font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring disabled:pointer-events-none disabled:opacity-50 cursor-pointer select-none",
  {
    variants: {
      variant: {
        default: "bg-action text-action-foreground hover:bg-action-hover",
        secondary: "border border-border bg-card text-foreground hover:bg-surface-secondary",
        ghost: "text-foreground hover:bg-surface-secondary",
        destructive: "bg-destructive text-destructive-foreground hover:bg-destructive/90",
        link: "text-primary underline-offset-4 hover:underline",
        brand: "bg-primary text-primary-foreground hover:bg-primary-hover",
      },
      // On a touch screen every button is at least 44 px high (and an icon button as wide).
      size: {
        sm: "h-8 px-3 text-xs pointer-coarse:h-11",
        md: "h-9 px-4 text-sm pointer-coarse:h-11",
        lg: "h-11 px-6 text-base",
        icon: "h-8 w-8 p-0 pointer-coarse:h-11 pointer-coarse:w-11",
      },
    },
    defaultVariants: { variant: "default", size: "md" },
  },
);

export type ButtonProps = JSX.ButtonHTMLAttributes<HTMLButtonElement> &
  VariantProps<typeof buttonVariants> & {
    /** Shows a spinner and disables the button. */
    loading?: boolean;
    fullWidth?: boolean;
  };

export function Button(props: ButtonProps) {
  const [local, rest] = splitProps(props, [
    "class",
    "variant",
    "size",
    "loading",
    "fullWidth",
    "children",
    "disabled",
    "type",
  ]);
  return (
    <button
      type={local.type ?? "button"}
      class={cn(
        buttonVariants({ variant: local.variant, size: local.size }),
        local.fullWidth && "w-full",
        local.class,
      )}
      disabled={local.disabled || local.loading}
      aria-busy={local.loading ? "true" : undefined}
      {...rest}
    >
      <Show when={local.loading}>
        <Spinner class="h-3.5 w-3.5" />
      </Show>
      {local.children}
    </button>
  );
}

export type LinkButtonProps = JSX.AnchorHTMLAttributes<HTMLAnchorElement> &
  VariantProps<typeof buttonVariants>;

/** An anchor styled as a button, for navigation actions. */
export function LinkButton(props: LinkButtonProps) {
  const [local, rest] = splitProps(props, ["class", "variant", "size"]);
  return (
    <a
      class={cn(buttonVariants({ variant: local.variant, size: local.size }), local.class)}
      {...rest}
    />
  );
}
