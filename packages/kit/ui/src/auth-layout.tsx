import { toggle as toggleTheme } from "@ever-one/theme";
import Moon from "lucide-solid/icons/moon";
import Sun from "lucide-solid/icons/sun";
import type { JSX } from "solid-js";
import { Logo } from "./logo";

/**
 * The split-screen sign-in frame (design.md §4): the form on the left, the brand panel on the
 * right from `lg` up. CSS-only, so the sign-in page keeps its Lighthouse budget.
 */
export function AuthLayout(props: { title: string; subtitle?: string; children: JSX.Element }) {
  return (
    <div class="flex min-h-screen bg-background text-foreground">
      {/* The page's one `main` landmark (it renders outside the shell); the fixed theme toggle
          sits inside it so no content is outside a landmark. */}
      <main class="flex w-full flex-col justify-center px-6 py-12 sm:px-12 lg:w-1/2">
        <button
          type="button"
          class="fixed top-4 right-4 z-10 rounded-md p-2 text-muted-foreground hover:bg-surface-secondary"
          onClick={toggleTheme}
          aria-label="Toggle theme"
        >
          <Sun class="hidden h-4 w-4 dark:block" />
          <Moon class="h-4 w-4 dark:hidden" />
        </button>
        <div class="mx-auto w-full max-w-md">
          <Logo />
          <h1 class="mt-10 text-3xl font-bold tracking-tight">{props.title}</h1>
          {props.subtitle ? (
            <p class="mt-2 text-sm text-muted-foreground">{props.subtitle}</p>
          ) : null}
          <div class="mt-8">{props.children}</div>
        </div>
      </main>
      <div class="relative hidden w-1/2 overflow-hidden bg-auth-bg lg:block" aria-hidden="true">
        <div class="absolute inset-0 bg-[radial-gradient(circle_at_30%_20%,rgba(98,9,187,0.45),transparent_55%),radial-gradient(circle_at_80%_70%,rgba(59,130,246,0.35),transparent_50%)]" />
        <div class="relative flex h-full flex-col justify-center px-16 text-white">
          <span class="inline-flex w-fit items-center gap-2 rounded-full border border-white/15 bg-white/5 px-3 py-1 text-xs">
            <span class="h-1.5 w-1.5 animate-pulse rounded-full bg-violet-400" />
            Open source · Apache-2.0
          </span>
          <p class="mt-6 max-w-md text-3xl font-semibold leading-tight">
            Your Ever Zero apps, hosted — teams, projects, console, deployments, all live.
          </p>
          <ol class="mt-10 grid max-w-md gap-3 text-sm text-white/80">
            <li class="rounded-lg border border-white/10 bg-white/5 px-4 py-3">1 · Sign in</li>
            <li class="rounded-lg border border-white/10 bg-white/5 px-4 py-3">
              2 · Connect GitHub
            </li>
            <li class="rounded-lg border border-white/10 bg-white/5 px-4 py-3">
              3 · Create or import a project
            </li>
            <li class="rounded-lg border border-white/10 bg-white/5 px-4 py-3">
              4 · Open the console and ship
            </li>
          </ol>
        </div>
      </div>
    </div>
  );
}
