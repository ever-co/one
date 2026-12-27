import {
  A,
  type ChecklistStep,
  can,
  checklistFor,
  installedPlugins,
  me,
  overviewCardsFor,
} from "@ever-one/plugin-sdk";
import { Button, cn, Loading, PageHeader, Section, StatusChip } from "@ever-one/ui";
import ArrowRight from "lucide-solid/icons/arrow-right";
import LayoutDashboard from "lucide-solid/icons/layout-dashboard";
import { createMemo, createResource, createSignal, For, Show, Suspense } from "solid-js";
import { Dynamic } from "solid-js/web";

/** A step and whether it is done; a step whose check failed is left out. */
type Checked = { step: ChecklistStep; done: boolean };

async function check(steps: ChecklistStep[]): Promise<Checked[]> {
  const results = await Promise.all(
    steps.map(async (step) => {
      try {
        return { step, done: await step.done() };
      } catch {
        return null;
      }
    }),
  );
  return results.filter((r): r is Checked => r !== null);
}

/**
 * Getting started, derived from facts each time (spec 046 decision 17): what is done is read from
 * the API, never stored. When every step is done it says so in one line.
 */
function Checklist() {
  const steps = createMemo(() => checklistFor(installedPlugins(), can));
  const [checked] = createResource(steps, check);
  const [hidden, setHidden] = createSignal(false);
  const done = () => (checked() ?? []).filter((c) => c.done).length;
  const total = () => (checked() ?? []).length;
  const complete = () => total() > 0 && done() === total();

  return (
    <Show when={!hidden() && steps().length > 0}>
      <Section
        title="Get started"
        description={
          checked.loading || !checked()
            ? "Checking what is done…"
            : complete()
              ? "Every step is done. This list goes away when you hide it."
              : `${done()} of ${total()} done. Each step is checked again whenever you open this page.`
        }
        actions={
          <Button size="sm" variant="ghost" onClick={() => setHidden(true)}>
            Hide
          </Button>
        }
      >
        <Show when={checked()} fallback={<Loading />}>
          {(list) => (
            <ol class="grid gap-2 @3xl/main:grid-cols-2">
              <For each={list()}>
                {(item, index) => (
                  <li>
                    <A
                      href={item.step.href}
                      class={cn(
                        "group flex items-start gap-3 rounded-lg border px-3 py-2.5 transition-colors",
                        item.done
                          ? "border-border bg-surface-secondary/40"
                          : "border-border bg-card hover:border-border-strong",
                      )}
                    >
                      <span
                        class={cn(
                          "mt-0.5 flex h-5 w-5 shrink-0 items-center justify-center rounded-full border text-[11px] font-semibold",
                          item.done
                            ? "border-success/40 bg-success/15 text-emerald-700 dark:text-emerald-400"
                            : "border-border text-muted-foreground",
                        )}
                        aria-hidden="true"
                      >
                        {item.done ? "✓" : index() + 1}
                      </span>
                      <span class="min-w-0 flex-1">
                        <span
                          class={cn(
                            "block text-sm font-medium",
                            item.done && "text-muted-foreground",
                          )}
                        >
                          {item.step.label}
                        </span>
                        <Show when={item.step.description}>
                          <span class="block text-xs text-muted-foreground">
                            {item.step.description}
                          </span>
                        </Show>
                      </span>
                      <Show
                        when={item.done}
                        fallback={
                          <ArrowRight class="mt-0.5 h-4 w-4 shrink-0 text-subtle-foreground transition-transform group-hover:translate-x-0.5" />
                        }
                      >
                        <StatusChip tone="success" label="Done" />
                      </Show>
                    </A>
                  </li>
                )}
              </For>
            </ol>
          )}
        </Show>
      </Section>
    </Show>
  );
}

/**
 * The team's Overview: getting started, then a card from each part of the platform this
 * installation runs (projects, resources, operations, servers, spend). A plugin adds a card with
 * `overviewCards` and a step with `checklist`.
 */
export default function OverviewPage() {
  const cards = createMemo(() => overviewCardsFor(installedPlugins(), can));
  return (
    <>
      <PageHeader
        title="Overview"
        description={`What ${me()?.workspace.name ?? "this team"} runs, what is happening now, and what to do next.`}
        icon={<LayoutDashboard class="h-4 w-4" />}
      />
      <Checklist />
      <div class="grid gap-4 @3xl/main:grid-cols-2 @6xl/main:grid-cols-3">
        <For each={cards()}>
          {(card) => (
            <div class={card.wide ? "@3xl/main:col-span-2" : undefined}>
              <Suspense fallback={<Loading />}>
                <Dynamic component={card.component} />
              </Suspense>
            </div>
          )}
        </For>
      </div>
    </>
  );
}
