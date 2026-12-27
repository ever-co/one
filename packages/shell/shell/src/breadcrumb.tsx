import {
  type FrontendPlugin,
  fillHref,
  me,
  type NavItem,
  pageCrumbs,
  scopeSwitchersFor,
} from "@ever-one/plugin-sdk";
import { A } from "@solidjs/router";
import { createMemo, For, type JSX, Show, Suspense } from "solid-js";
import { Dynamic } from "solid-js/web";

function Divider() {
  return (
    <span class="shrink-0 text-subtle-foreground" aria-hidden="true">
      /
    </span>
  );
}

function Step(props: { children: JSX.Element; class?: string }) {
  return (
    <li class={`flex min-w-0 items-center gap-1.5 ${props.class ?? ""}`}>
      <Divider />
      {props.children}
    </li>
  );
}

/**
 * The header's breadcrumb: where you are, scope by scope. The team first; then the scope pickers
 * plugins provide (the project, the environment), which are also how you move between them; then
 * the page (its navigation item) and what is open on it (the crumbs the page adds).
 *
 * On a phone only the pickers show: the menu button already says where the navigation is.
 */
export function Breadcrumb(props: {
  plugins: FrontendPlugin[];
  projectId: string | null;
  /** The navigation item the current page belongs to. */
  current: NavItem | null;
}) {
  const switchers = createMemo(() =>
    scopeSwitchersFor(props.plugins).filter((s) => !s.needsProject || props.projectId !== null),
  );
  const team = () => me()?.workspace.name;
  // The page's own crumbs end the trail; without them the nav item is where you are.
  const extra = () => pageCrumbs();
  const crumb = "truncate rounded-sm text-muted-foreground hover:text-foreground";
  const here = "truncate font-medium text-foreground";

  // The landmark is "Location", not "Breadcrumb": a page may carry a breadcrumb of its own, and
  // two landmarks of one name cannot be told apart.
  return (
    <nav aria-label="Location" class="min-w-0 flex-1">
      <ol class="flex min-w-0 items-center gap-1.5 text-sm">
        <Show when={team()}>
          {(name) => (
            <li class="hidden min-w-0 shrink items-center md:flex">
              <A href="/" class={crumb} end>
                {name()}
              </A>
            </li>
          )}
        </Show>
        <For each={switchers()}>
          {(switcher, index) => (
            // A narrow header shrinks the pickers (their labels truncate) instead of overlapping.
            <li class="flex min-w-0 shrink items-center gap-1.5">
              <span class={index() === 0 ? "hidden md:inline" : undefined}>
                <Divider />
              </span>
              {/* A picker is a plugin's lazy chunk: the trail around it shows at once. */}
              <Suspense
                fallback={<span class="h-4 w-20 animate-pulse rounded bg-surface-secondary" />}
              >
                <Dynamic
                  component={switcher.component}
                  projectId={props.projectId}
                  environmentApplies={Boolean(props.current?.environments)}
                />
              </Suspense>
            </li>
          )}
        </For>
        <Show when={props.current}>
          {(item) => (
            <Step class="hidden lg:flex">
              <Show
                when={extra().length > 0}
                fallback={
                  <span class={here} aria-current="page">
                    {item().label}
                  </span>
                }
              >
                <A href={fillHref(item().href, props.projectId)} class={crumb}>
                  {item().label}
                </A>
              </Show>
            </Step>
          )}
        </Show>
        <For each={extra()}>
          {(step, index) => (
            <Step class="hidden lg:flex">
              <Show
                when={step.href && index() < extra().length - 1 ? step.href : undefined}
                fallback={
                  <span
                    class={here}
                    aria-current={index() === extra().length - 1 ? "page" : undefined}
                  >
                    {step.label}
                  </span>
                }
              >
                {(href) => (
                  <A href={href()} class={crumb}>
                    {step.label}
                  </A>
                )}
              </Show>
            </Step>
          )}
        </For>
      </ol>
    </nav>
  );
}
