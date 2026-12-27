import { For, Show } from "solid-js";
import { cn } from "./cn";
import { Table, Td, THead, Th, Tr } from "./layout";
import { StatusChip } from "./status";
import type { StatusIcon, StatusTone } from "./status-vocabulary";

/** What a plan does to one thing. */
export type PlanAction = "create" | "update" | "unchanged" | "delete" | "missing" | "replace";

/** One line of a plan: what happens to what, and the changes when it is an update. */
export interface PlanRow {
  action: PlanAction;
  /** What it acts on, as a person names it: `production/web`. */
  target: string;
  /** Its kind: `app`, `environment`. */
  kind?: string;
  changes?: string[];
}

const ACTIONS: Record<PlanAction, { label: string; tone: StatusTone; icon: StatusIcon }> = {
  create: { label: "Create", tone: "success", icon: "check" },
  update: { label: "Update", tone: "info", icon: "clock" },
  replace: { label: "Replace", tone: "warning", icon: "warning" },
  unchanged: { label: "Unchanged", tone: "neutral", icon: "dot" },
  missing: { label: "Not in the file", tone: "warning", icon: "dashed" },
  delete: { label: "Delete", tone: "danger", icon: "error" },
};

/** How many rows of each action a plan has, in the order the summary says them. */
export function planSummary(rows: PlanRow[]): { action: PlanAction; count: number }[] {
  const order: PlanAction[] = ["create", "update", "replace", "delete", "missing", "unchanged"];
  return order
    .map((action) => ({ action, count: rows.filter((r) => r.action === action).length }))
    .filter((s) => s.count > 0);
}

/**
 * A plan before it is applied (spec 046 `PlanPreview`): one row per thing it touches, with what
 * happens to it as a chip (Create, Update, Replace, Delete, Not in the file, Unchanged) and the
 * changes of an update. Unchanged rows fold away unless asked for.
 */
export function PlanPreview(props: {
  rows: PlanRow[];
  /** What the plan is of, for the table's caption: "the import". */
  caption: string;
  /** Show the rows that do not change (default false). */
  showUnchanged?: boolean;
  class?: string;
}) {
  const shown = () => props.rows.filter((r) => props.showUnchanged || r.action !== "unchanged");
  const summary = () => planSummary(props.rows);
  return (
    <div class={cn("space-y-2", props.class)}>
      <p
        class="flex flex-wrap items-center gap-1.5 text-xs text-muted-foreground"
        aria-live="polite"
      >
        <Show when={summary().length > 0} fallback="Nothing to do.">
          <For each={summary()}>
            {(s) => (
              <StatusChip
                tone={ACTIONS[s.action].tone}
                icon={ACTIONS[s.action].icon}
                label={`${s.count} ${ACTIONS[s.action].label.toLowerCase()}`}
              />
            )}
          </For>
        </Show>
      </p>
      <Show when={shown().length > 0}>
        <Table class="max-h-72 overflow-y-auto">
          <caption class="sr-only">{props.caption}</caption>
          <THead>
            <tr>
              <Th>Change</Th>
              <Th>What</Th>
              <Th class="hidden sm:table-cell">Details</Th>
            </tr>
          </THead>
          <tbody>
            <For each={shown()}>
              {(row) => (
                <Tr>
                  <Td class="whitespace-nowrap align-top">
                    <StatusChip
                      tone={ACTIONS[row.action].tone}
                      icon={ACTIONS[row.action].icon}
                      label={ACTIONS[row.action].label}
                    />
                  </Td>
                  <Td class="align-top">
                    <span class="break-all font-mono font-medium">{row.target}</span>
                    <Show when={row.kind}>
                      <span class="ml-2 text-muted-foreground">{row.kind}</span>
                    </Show>
                    {/* On a phone the changes go under what they change, not in a third column. */}
                    <Show when={(row.changes ?? []).length > 0}>
                      <ul class="mt-1 space-y-0.5 break-all font-mono text-muted-foreground sm:hidden">
                        <For each={row.changes}>{(c) => <li>{c}</li>}</For>
                      </ul>
                    </Show>
                  </Td>
                  <Td class="hidden align-top sm:table-cell">
                    <Show
                      when={(row.changes ?? []).length > 0}
                      fallback={<span class="text-muted-foreground">—</span>}
                    >
                      <ul class="space-y-0.5 break-all font-mono">
                        <For each={row.changes}>{(c) => <li>{c}</li>}</For>
                      </ul>
                    </Show>
                  </Td>
                </Tr>
              )}
            </For>
          </tbody>
        </Table>
      </Show>
    </div>
  );
}
