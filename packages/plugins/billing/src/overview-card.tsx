import { A, api, me, useLiveQuery } from "@ever-one/plugin-sdk";
import { Figure, formatDateTime, Loaded, StatusChip, SummaryCard } from "@ever-one/ui";
import CreditCard from "lucide-solid/icons/credit-card";
import { Show } from "solid-js";
import { money, type Overview, paused } from "./model";

/** This period's spend on the Overview: spent, the cap, and whether work is paused. */
export default function SpendCard() {
  const [data, { refetch }] = useLiveQuery(
    () => api.get<Overview>("/v1/billing"),
    () => (me() ? [`billing:${me()?.workspace.id}`] : []),
  );
  return (
    <SummaryCard
      title="This period"
      icon={<CreditCard class="h-4 w-4" />}
      link={
        <A href="/settings/billing" class="text-primary hover:underline">
          Billing
        </A>
      }
    >
      <Loaded resource={data} subject="billing" onRetry={refetch}>
        {(o) => (
          <>
            <div class="grid grid-cols-3 gap-3">
              <Figure value={money(o().spent_minor)} label="spent" />
              <Figure value={o().cap_minor > 0 ? money(o().cap_minor) : "none"} label="spend cap" />
              <Figure value={o().plan.name} label="plan" />
            </div>
            <p class="flex flex-wrap items-center gap-2 text-sm text-muted-foreground">
              <Show
                when={paused(o())}
                fallback={
                  <Show
                    when={o().alert}
                    fallback={<span>Ends {formatDateTime(o().period_end)}.</span>}
                  >
                    <StatusChip tone="warning" label={`${o().percent}% of the cap`} />
                  </Show>
                }
              >
                <StatusChip tone="danger" label="Metered work is paused" />
                <span>{o().reason}</span>
              </Show>
            </p>
          </>
        )}
      </Loaded>
    </SummaryCard>
  );
}
