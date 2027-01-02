import { api, me, problemMessage, useLiveQuery, useSearchParams } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, formatDateTime, Loaded, PageHeader, toast } from "@ever-one/ui";
import CreditCard from "lucide-solid/icons/credit-card";
import { createEffect, createMemo, createSignal, Match, Show, Switch } from "solid-js";
import {
  type CheckoutAnswer,
  cancellable,
  type Overview,
  type Plan,
  paused,
  sentence,
  standingView,
} from "../model";
import {
  goTo,
  MetersSection,
  PlanSection,
  PlansSection,
  RecentUsage,
  SpendSection,
} from "../sections";
import { createUsageFeed } from "../usage-feed";

// ── /settings/billing ───────────────────────────────────────────────────────

const topics = () => (me() ? [`billing:${me()?.workspace.id}`] : []);

/** Back from the provider's checkout or portal (`?checkout=`). */
function ReturnNotice(props: { outcome: string; onDismiss: () => void }) {
  const view = () =>
    props.outcome === "success"
      ? {
          tone: "success" as const,
          title: "Payment received",
          text: "The plan and credit update as soon as the provider confirms; this page follows live.",
        }
      : props.outcome === "cancelled"
        ? { tone: "info" as const, title: "Checkout canceled", text: "Nothing changed." }
        : {
            tone: "info" as const,
            title: "Back from the billing portal",
            text: "Changes made there show up here once the provider reports them.",
          };
  return (
    <Alert tone={view().tone} class="mb-6" title={view().title}>
      <div class="mt-1 flex flex-wrap items-center justify-between gap-2">
        <span>{view().text}</span>
        <Button size="sm" variant="ghost" onClick={() => props.onDismiss()}>
          Dismiss
        </Button>
      </div>
    </Alert>
  );
}

/** Why metered work is paused, a failed payment, an ending plan, or the 75% alert. */
function StandingBanner(props: { overview: Overview; busy: string | null; onPortal: () => void }) {
  const o = () => props.overview;
  const paid = () => o().plan.paid;
  return (
    <Switch>
      <Match when={paused(o())}>
        <Alert tone="danger" class="mb-6" title="New metered work is paused">
          <p class="mt-1 text-sm">
            {sentence(o().reason) || `${standingView(o().standing).label}.`} Nothing was deleted,
            and sites keep serving.
          </p>
          <Show when={o().can_manage}>
            <div class="mt-3 flex flex-wrap gap-2">
              <Show when={o().standing === "trial_paused" && o().provider}>
                <Button
                  size="sm"
                  loading={props.busy === "portal"}
                  onClick={() => props.onPortal()}
                >
                  Add a payment method
                </Button>
              </Show>
              <Show when={o().standing !== "trial_paused" && paid()}>
                <a href="#spend-cap" class="text-sm font-medium underline">
                  Raise the cap
                </a>
              </Show>
              <Show when={o().standing !== "trial_paused" && !paid()}>
                <a href="#plans" class="text-sm font-medium underline">
                  Upgrade
                </a>
              </Show>
              <Show when={o().standing !== "trial_paused" && o().provider}>
                <a href="#credit" class="text-sm font-medium underline">
                  Add credit
                </a>
              </Show>
            </div>
          </Show>
        </Alert>
      </Match>
      <Match when={o().standing === "past_due"}>
        <Alert tone="warning" class="mb-6" title="Payment past due — access continues">
          <p class="mt-1 text-sm">
            The last payment failed. Nothing stops meanwhile; update the payment method so the next
            one goes through.
          </p>
          <Show when={o().can_manage && o().provider}>
            <Button
              size="sm"
              variant="secondary"
              class="mt-3"
              loading={props.busy === "portal"}
              onClick={() => props.onPortal()}
            >
              Update the payment method
            </Button>
          </Show>
        </Alert>
      </Match>
      <Match when={o().alert}>
        <Alert
          tone="warning"
          class="mb-6"
          title={`This period's spend is at ${o().percent}% of its limit`}
        >
          <p class="mt-1 text-sm">
            Once spend reaches the limit, new metered work (builder time and BYO charges included)
            pauses until the cap is raised or credit is added. Sites keep serving.
          </p>
        </Alert>
      </Match>
    </Switch>
  );
}

/** Ends the paid plan: at the end of the period (the default) or now. */
function CancelDialog(props: { overview: Overview; onClose: () => void; onDone: () => void }) {
  const [atPeriodEnd, setAtPeriodEnd] = createSignal(true);
  const [busy, setBusy] = createSignal(false);
  const cancel = async () => {
    setBusy(true);
    try {
      await api.post("/v1/billing/cancel", { at_period_end: atPeriodEnd() });
      toast(
        atPeriodEnd()
          ? `${props.overview.plan.name} ends on ${formatDateTime(props.overview.period_end)}`
          : "Subscription canceled",
        { description: "The team moves to Hobby. Nothing is deleted.", tone: "success" },
      );
      props.onDone();
      props.onClose();
    } catch (error) {
      toast("Could not cancel", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose()}
      title={`Cancel ${props.overview.plan.name}?`}
      description="The team moves to Hobby: its included time, no overage beyond credit. Projects and data stay."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose()}>
            Keep {props.overview.plan.name}
          </Button>
          <Button variant="destructive" loading={busy()} onClick={() => void cancel()}>
            Cancel subscription
          </Button>
        </>
      }
    >
      <fieldset class="space-y-2 text-sm">
        <legend class="sr-only">When</legend>
        <label class="flex cursor-pointer items-start gap-2">
          <input
            type="radio"
            name="cancel-when"
            class="mt-1"
            checked={atPeriodEnd()}
            onChange={() => setAtPeriodEnd(true)}
          />
          <span>
            At the end of this period
            <span class="block text-xs text-muted-foreground">
              {props.overview.plan.name} stays until {formatDateTime(props.overview.period_end)}.
            </span>
          </span>
        </label>
        <label class="flex cursor-pointer items-start gap-2">
          <input
            type="radio"
            name="cancel-when"
            class="mt-1"
            checked={!atPeriodEnd()}
            onChange={() => setAtPeriodEnd(false)}
          />
          <span>
            Now
            <span class="block text-xs text-muted-foreground">
              Hobby limits apply at once; usage past them may pause.
            </span>
          </span>
        </label>
      </fieldset>
    </Dialog>
  );
}

export default function TeamBilling() {
  const [search, setSearch] = useSearchParams();
  const [overview, { refetch }] = useLiveQuery(() => api.get<Overview>("/v1/billing"), topics);
  const usage = createUsageFeed(topics);
  const [busy, setBusy] = createSignal<string | null>(null);
  const [canceling, setCanceling] = createSignal(false);
  const outcome = () => (typeof search.checkout === "string" ? search.checkout : null);
  const loaded = () => (overview.error ? undefined : overview());

  /** Runs an action that ends on the provider's page (or in place), with one busy key. */
  const act = async (key: string, failure: string, run: () => Promise<void>) => {
    setBusy(key);
    try {
      await run();
    } catch (error) {
      toast(failure, { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(null);
    }
  };
  const portal = () =>
    act("portal", "Could not open the billing portal", async () => {
      goTo((await api.post<{ url: string }>("/v1/billing/portal")).url);
    });
  const sync = (quiet = false) =>
    act("sync", "Could not sync with the provider", async () => {
      await api.post("/v1/billing/sync");
      if (!quiet) toast("Synced with the provider", { tone: "success" });
      refetch();
    });
  const checkout = (plan: Plan) =>
    act(plan.key, "Could not change the plan", async () => {
      const answer = await api.post<CheckoutAnswer>("/v1/billing/checkout", { plan: plan.key });
      if ("changed" in answer) {
        toast(`Now on ${plan.name}`, { tone: "success" });
        refetch();
        return;
      }
      goTo(answer.url);
    });

  // Back from a checkout or the portal: ask the provider once, so the page needn't wait for its
  // webhook (only someone who manages billing may). A memo, so live refetches don't re-run it.
  const returned = createMemo(() =>
    loaded()?.can_manage && loaded()?.provider ? outcome() : null,
  );
  let synced = false;
  createEffect(() => {
    const back = returned();
    if (synced || (back !== "success" && back !== "portal")) return;
    synced = true;
    void sync(true);
  });

  return (
    <>
      <PageHeader
        title="Billing"
        description="The team's plan, the time its projects and builders use, and what that costs. Time-based, with no flat seat fees."
        icon={<CreditCard class="h-4 w-4" />}
      />
      <Show when={outcome()}>
        {(o) => <ReturnNotice outcome={o()} onDismiss={() => setSearch({ checkout: undefined })} />}
      </Show>
      <Loaded resource={overview} subject="billing" onRetry={refetch}>
        {(o) => (
          <>
            <StandingBanner overview={o()} busy={busy()} onPortal={() => void portal()} />
            <Show when={o().cancel_at_period_end}>
              <Alert
                tone="info"
                class="mb-6"
                title={`${o().plan.name} ends on ${formatDateTime(o().period_end)}`}
              >
                <p class="mt-1 text-sm">Then the team moves to Hobby. Nothing is deleted.</p>
              </Alert>
            </Show>
            <Show when={!o().provider}>
              <Alert tone="info" class="mb-6" title="Payments are not configured">
                <p class="mt-1 text-sm">
                  This installation has no payments provider, so plans, credit and the portal are
                  not available here. Usage is still measured.
                </p>
              </Alert>
            </Show>
            <div class="grid gap-x-6 lg:grid-cols-2">
              <PlanSection
                overview={o()}
                busy={busy()}
                cancellable={cancellable(o())}
                onPortal={() => void portal()}
                onSync={() => void sync()}
                onCancel={() => setCanceling(true)}
              />
              <SpendSection overview={o()} onChanged={refetch} />
            </div>
            <MetersSection overview={o()} />
            <Show when={!o().plan.unlimited}>
              <PlansSection
                overview={o()}
                busy={busy()}
                onCheckout={(plan) => void checkout(plan)}
                onDowngrade={() => setCanceling(true)}
              />
            </Show>
            <RecentUsage feed={usage} />
            <Show when={canceling()}>
              <CancelDialog overview={o()} onClose={() => setCanceling(false)} onDone={refetch} />
            </Show>
          </>
        )}
      </Loaded>
    </>
  );
}
