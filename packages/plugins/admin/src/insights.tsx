import { api } from "@ever-one/plugin-sdk";
import {
  Badge,
  EmptyState,
  formatDateTime,
  Loaded,
  Table,
  Tabs,
  Td,
  THead,
  Th,
  Tr,
} from "@ever-one/ui";
import { createMemo, createResource, createSignal, For, Show } from "solid-js";
import { type AnalyticsRow, type Lead, sparkline, summarize } from "./model";
import { guarded, type TabProps } from "./shared";

// ── leads ───────────────────────────────────────────────────────────────────

/** Contact-sales requests, newest first (the latest 200). */
export function LeadsTab(props: TabProps) {
  const guard = guarded(props.stepUp);
  const [rows, { refetch }] = createResource(() => guard(api.get<Lead[]>("/v1/contact/leads")));
  return (
    <Loaded resource={rows} subject="leads" onRetry={refetch}>
      {(list) => (
        <Show
          when={list().length > 0}
          fallback={
            <EmptyState
              title="No leads yet"
              description="Requests from the contact-sales form show up here."
            />
          }
        >
          <Table>
            <THead>
              <tr>
                <Th>Received</Th>
                <Th>From</Th>
                <Th>Reason</Th>
                <Th align="right">Employees</Th>
                <Th align="right">Servers</Th>
                <Th>Message</Th>
              </tr>
            </THead>
            <tbody>
              <For each={list()}>
                {(lead) => (
                  <Tr>
                    <Td class="whitespace-nowrap text-muted-foreground">
                      {formatDateTime(lead.created_at)}
                    </Td>
                    <Td>
                      <span class="font-medium">{lead.name}</span>
                      <span class="block text-muted-foreground">
                        <a href={`mailto:${lead.email}`} class="hover:underline">
                          {lead.email}
                        </a>{" "}
                        · {lead.company}
                      </span>
                    </Td>
                    <Td>
                      <Badge tone="primary">{lead.reason}</Badge>
                      <Show when={lead.kubernetes}>
                        <Badge class="ml-1">Kubernetes</Badge>
                      </Show>
                    </Td>
                    <Td align="right">{lead.employees.toLocaleString()}</Td>
                    <Td align="right">{lead.servers.toLocaleString()}</Td>
                    <Td class="max-w-sm">
                      <details>
                        <summary class="cursor-pointer truncate">{lead.message}</summary>
                        <p class="mt-1 whitespace-pre-wrap text-muted-foreground">{lead.message}</p>
                      </details>
                    </Td>
                  </Tr>
                )}
              </For>
            </tbody>
          </Table>
        </Show>
      )}
    </Loaded>
  );
}

// ── analytics ───────────────────────────────────────────────────────────────

const WINDOWS = [
  { value: "7", label: "7 days" },
  { value: "30", label: "30 days" },
  { value: "90", label: "90 days" },
];

function Sparkline(props: { values: number[]; label: string }) {
  const width = 120;
  const height = 24;
  return (
    <svg
      viewBox={`-1 -1 ${width + 2} ${height + 2}`}
      width={width}
      height={height}
      class="text-primary"
      role="img"
      aria-label={props.label}
    >
      <path
        d={sparkline(props.values, width, height)}
        fill="none"
        stroke="currentColor"
        stroke-width="1.5"
        stroke-linejoin="round"
      />
    </svg>
  );
}

/** Product events per name over a window: pseudonymous counts, a trend per event. */
export function AnalyticsTab(props: TabProps) {
  const guard = guarded(props.stepUp);
  const [days, setDays] = createSignal("30");
  const [rows, { refetch }] = createResource(days, (d) =>
    guard(api.get<AnalyticsRow[]>(`/v1/analytics/summary?days=${encodeURIComponent(d)}`)),
  );
  const summary = createMemo(() => {
    const list = rows.error ? undefined : rows();
    return list ? summarize(list, Number(days()), new Date()) : undefined;
  });
  return (
    <>
      <div class="mb-4 flex flex-wrap items-center justify-between gap-3">
        <p class="text-xs text-muted-foreground">
          Events carry account and workspace ids, never names or emails. Page views count only
          people who allowed analytics.
        </p>
        <Tabs segmented value={days()} onChange={setDays} tabs={WINDOWS} />
      </div>
      <Loaded resource={rows} subject="analytics" onRetry={refetch}>
        {() => (
          <Show
            when={(summary()?.series.length ?? 0) > 0}
            fallback={<EmptyState title="No events in this window" />}
          >
            <Table>
              <THead>
                <tr>
                  <Th>Event</Th>
                  <Th align="right">Total</Th>
                  <Th align="right">Peak daily accounts</Th>
                  <Th align="right">Peak daily workspaces</Th>
                  <Th>Per day</Th>
                </tr>
              </THead>
              <tbody>
                <For each={summary()?.series ?? []}>
                  {(s) => (
                    <Tr>
                      <Td class="font-mono">{s.name}</Td>
                      <Td align="right" class="tabular-nums">
                        {s.total.toLocaleString()}
                      </Td>
                      <Td align="right" class="tabular-nums">
                        {s.peakAccounts.toLocaleString()}
                      </Td>
                      <Td align="right" class="tabular-nums">
                        {s.peakWorkspaces.toLocaleString()}
                      </Td>
                      <Td>
                        <Sparkline
                          values={s.counts}
                          label={`${s.name} per day over ${days()} days: ${s.counts.join(", ")}`}
                        />
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
          </Show>
        )}
      </Loaded>
    </>
  );
}
