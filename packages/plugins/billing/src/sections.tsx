import { api, problemMessage } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  Card,
  CardContent,
  cn,
  EmptyState,
  Field,
  formatDateTime,
  Input,
  LinkButton,
  Loading,
  LoadMore,
  ProblemState,
  Section,
  Table,
  Td,
  THead,
  Th,
  Tr,
  toast,
} from "@ever-one/ui";
import Gauge from "lucide-solid/icons/gauge";
import { createEffect, createSignal, For, Show } from "solid-js";
import {
  allowanceLabel,
  builderNote,
  capError,
  clusterLine,
  dollarsInput,
  featureLabel,
  fill,
  includedSummary,
  meterHint,
  meterLabel,
  money,
  type Overview,
  overAllowance,
  type Plan,
  type PlanAction,
  parseDollars,
  period,
  planAction,
  planRank,
  price,
  providerLabel,
  quantity,
  redirectTarget,
  standingView,
  statusView,
  topUpError,
} from "./model";
import type { createUsageFeed } from "./usage-feed";

// ── building blocks ─────────────────────────────────────────────────────────

const BAR: Record<"primary" | "warning" | "danger", string> = {
  primary: "bg-primary",
  warning: "bg-warning",
  danger: "bg-destructive",
};

/** A horizontal meter; `percent` is clamped to 0–100. */
function Bar(props: { percent: number; tone: keyof typeof BAR; label: string }) {
  const width = () => Math.max(0, Math.min(100, Math.round(props.percent)));
  return (
    <div
      class="h-2 w-full overflow-hidden rounded-full bg-surface-secondary"
      role="progressbar"
      aria-label={props.label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={width()}
    >
      <div
        class={cn("h-full rounded-full transition-[width]", BAR[props.tone])}
        style={{ width: `${width()}%` }}
      />
    </div>
  );
}

/** Sends the browser to a provider's page (checkout, portal); refuses an unusable link. */
export function goTo(url: unknown) {
  const to = redirectTarget(url);
  if (!to) throw new Error("The payments provider returned an unusable link.");
  window.location.assign(to);
}

// ── the plan ────────────────────────────────────────────────────────────────

export function PlanSection(props: {
  overview: Overview;
  busy: string | null;
  onPortal: () => void;
  onSync: () => void;
  onCancel: () => void;
  cancellable: boolean;
}) {
  const o = () => props.overview;
  const status = () => statusView(o().status);
  const standing = () => standingView(o().standing);
  const lapsed = () => o().subscribed_plan && o().subscribed_plan !== o().plan.key;
  return (
    <Section
      title="Plan"
      description={`This period: ${period(o().period_start, o().period_end)}.`}
      actions={
        <Show when={o().can_manage && o().provider}>
          <div class="flex flex-wrap justify-end gap-2">
            <Show when={o().status !== "none"}>
              <Button
                size="sm"
                variant="secondary"
                loading={props.busy === "portal"}
                onClick={() => props.onPortal()}
              >
                Billing portal
              </Button>
            </Show>
            <Button
              size="sm"
              variant="ghost"
              loading={props.busy === "sync"}
              onClick={() => props.onSync()}
            >
              Sync
            </Button>
          </div>
        </Show>
      }
    >
      <div class="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <span class="text-2xl font-semibold tracking-tight">{o().plan.name}</span>
        <span class="text-sm text-muted-foreground">{price(o().plan)}</span>
        <Badge tone={status().tone}>{status().label}</Badge>
        <Badge tone={standing().tone}>{standing().label}</Badge>
      </div>
      <Show when={o().plan.description}>
        <p class="mt-2 text-sm text-muted-foreground">{o().plan.description}</p>
      </Show>
      <Show when={lapsed()}>
        <p class="mt-2 text-sm">
          The subscription names <strong>{o().subscribed_plan}</strong>, but it is not live, so{" "}
          {o().plan.name} limits apply.
        </p>
      </Show>
      <div class="mt-3 space-y-1 text-sm">
        <p>
          Builders{" "}
          <span class="tabular-nums">
            {o().builders.count} / {allowanceLabel(o().builders.allowance)}
          </span>
        </p>
        <p class="text-xs text-muted-foreground">{builderNote(o())}</p>
        <Show when={overAllowance(o().builders)}>
          <p class="text-xs text-amber-700 dark:text-amber-400">
            Builders exceed your plan allowance. Upgrade to add builders.
          </p>
        </Show>
      </div>
      <Show when={o().plan.features.length > 0}>
        <ul class="mt-3 flex flex-wrap gap-1.5">
          <For each={o().plan.features}>
            {(f) => (
              <li>
                <Badge tone="primary">{featureLabel(f)}</Badge>
              </li>
            )}
          </For>
        </ul>
      </Show>
      <p class="mt-3 text-xs text-muted-foreground">
        Payments: {providerLabel(o().provider)}
        <Show when={o().synced_at}> · synced {formatDateTime(o().synced_at)}</Show>
      </p>
      <Show when={o().can_manage && props.cancellable}>
        <div class="mt-4 border-t border-border pt-4">
          <Button size="sm" variant="ghost" onClick={() => props.onCancel()}>
            Cancel subscription
          </Button>
        </div>
      </Show>
    </Section>
  );
}

// ── usage meters ────────────────────────────────────────────────────────────

export function MetersSection(props: { overview: Overview }) {
  const rates = () => props.overview.rates;
  return (
    <Section
      title="Usage this period"
      description={`What ${props.overview.plan.name} includes, and what went past it.`}
    >
      <Show
        when={props.overview.usage.length > 0}
        fallback={<p class="text-sm text-muted-foreground">Nothing used yet this period.</p>}
      >
        <ul class="space-y-5">
          <For each={props.overview.usage}>
            {(line) => {
              const f = () => fill(line);
              return (
                <li class="space-y-1.5">
                  <div class="flex flex-wrap items-baseline justify-between gap-2 text-sm">
                    <span>
                      <span class="font-medium">{meterLabel(line.meter)}</span>
                      <Show when={meterHint(line.meter, rates())}>
                        <span class="ml-2 text-xs text-muted-foreground">
                          {meterHint(line.meter, rates())}
                        </span>
                      </Show>
                    </span>
                    <span class="tabular-nums">
                      {quantity(line.meter, line.used)}
                      <Show when={line.included > 0}>
                        <span class="text-muted-foreground">
                          {" "}
                          of {quantity(line.meter, line.included)} included
                        </span>
                      </Show>
                    </span>
                  </div>
                  <Bar
                    percent={f().percent}
                    tone={f().over ? "warning" : "primary"}
                    label={`${meterLabel(line.meter)} used`}
                  />
                  <Show when={line.overage_minor > 0}>
                    <p class="text-xs text-amber-700 dark:text-amber-400">
                      {money(line.overage_minor)} past what is included
                    </p>
                  </Show>
                  <Show
                    when={
                      line.meter === "control_plane_cents" && props.overview.clusters.length > 0
                    }
                  >
                    <ul class="space-y-0.5 text-xs text-muted-foreground">
                      <For each={props.overview.clusters}>
                        {(c) => <li class="tabular-nums">{clusterLine(c, rates())}</li>}
                      </For>
                    </ul>
                  </Show>
                </li>
              );
            }}
          </For>
        </ul>
      </Show>
    </Section>
  );
}

// ── spend, cap and credit ───────────────────────────────────────────────────

export function SpendSection(props: { overview: Overview; onChanged: () => void }) {
  const o = () => props.overview;
  const paid = () => o().plan.paid;
  const [cap, setCap] = createSignal("");
  const [capTouched, setCapTouched] = createSignal(false);
  const [savingCap, setSavingCap] = createSignal(false);
  const [amount, setAmount] = createSignal("20");
  const [toppingUp, setToppingUp] = createSignal(false);
  // The editor follows the saved cap until someone types.
  createEffect(() => {
    if (!capTouched()) setCap(dollarsInput(o().cap_minor));
  });
  const capMinor = () => parseDollars(cap());
  const capProblem = () => (capTouched() ? capError(capMinor()) : null);
  const amountMinor = () => parseDollars(amount());
  const topUpProblem = () => (amount().trim() ? topUpError(amountMinor()) : null);
  const tone = () => (o().percent >= 100 ? "danger" : o().alert ? "warning" : "primary");

  const saveCap = async (event: SubmitEvent) => {
    event.preventDefault();
    setCapTouched(true);
    const minor = capMinor();
    if (capError(minor) || minor === null) return;
    setSavingCap(true);
    try {
      await api.put("/v1/billing/cap", { cap_minor: minor });
      toast(`Spend cap: ${money(minor)}`, { tone: "success" });
      setCapTouched(false);
      props.onChanged();
    } catch (error) {
      toast("Could not change the cap", { description: problemMessage(error), tone: "danger" });
    } finally {
      setSavingCap(false);
    }
  };

  const topUp = async (event: SubmitEvent) => {
    event.preventDefault();
    const minor = amountMinor();
    if (topUpError(minor) || minor === null) return;
    setToppingUp(true);
    try {
      const answer = await api.post<{ url: string }>("/v1/billing/top-up", { amount_minor: minor });
      goTo(answer.url);
    } catch (error) {
      toast("Could not start the top-up", { description: problemMessage(error), tone: "danger" });
      setToppingUp(false);
    }
  };

  return (
    <Section
      title="Spend"
      description="This period's overage against the team's limit: the spend cap plus prepaid credit."
    >
      <div class="space-y-2">
        <div class="flex flex-wrap items-baseline justify-between gap-2">
          <span class="text-2xl font-semibold tracking-tight tabular-nums">
            {money(o().spent_minor)}
            <span class="text-base font-normal text-muted-foreground">
              {" "}
              of {money(o().limit_minor)}
            </span>
          </span>
          <span class={cn("text-sm tabular-nums", o().alert && "font-medium")}>{o().percent}%</span>
        </div>
        <Bar percent={o().percent} tone={tone()} label="Spend against the limit" />
        <p class="text-xs text-muted-foreground">
          <Show
            when={paid()}
            fallback={
              <>
                On {o().plan.name} the cap doesn't apply: past the included time, only credit (
                {money(o().credit_minor)}) keeps metered work going.
              </>
            }
          >
            Cap {money(o().cap_minor)} + credit {money(o().credit_minor)}. Builder time and BYO
            charges count against it. Once spend reaches the limit, new metered work pauses; sites
            keep serving.
          </Show>
        </p>
      </div>

      <div class="mt-6 grid gap-6 border-t border-border pt-5 md:grid-cols-2">
        <form id="spend-cap" class="space-y-3" onSubmit={saveCap}>
          <Field
            label="Spend cap"
            for="billing-cap"
            hint="Per period, in dollars. The default is $100; $0 allows no overage."
            error={capProblem()}
          >
            <Input
              id="billing-cap"
              inputmode="decimal"
              autocomplete="off"
              disabled={!o().can_manage}
              value={cap()}
              aria-invalid={capProblem() !== null}
              onInput={(e) => {
                setCapTouched(true);
                setCap(e.currentTarget.value);
              }}
            />
          </Field>
          <Show when={o().can_manage}>
            <Button type="submit" size="sm" variant="secondary" loading={savingCap()}>
              Save cap
            </Button>
          </Show>
        </form>

        <form id="credit" class="space-y-3" onSubmit={topUp}>
          <div>
            <p class="mb-2 text-xs font-medium">Credit</p>
            <p class="text-2xl font-semibold tracking-tight tabular-nums">
              {money(o().credit_minor)}
            </p>
            <p class="mt-1 text-xs text-muted-foreground">
              Prepaid; it is spent after the included time, before the cap. Top-ups are charged at
              face value, with no fee; tax is added at checkout.
            </p>
          </div>
          <Show when={o().can_manage && o().provider}>
            <Field
              label="Add credit"
              for="billing-top-up"
              hint="$5 to $10,000, paid at the provider."
              error={topUpProblem()}
            >
              <div class="flex gap-2">
                <Input
                  id="billing-top-up"
                  inputmode="decimal"
                  autocomplete="off"
                  value={amount()}
                  aria-invalid={topUpProblem() !== null}
                  onInput={(e) => setAmount(e.currentTarget.value)}
                />
                <Button
                  type="submit"
                  variant="secondary"
                  loading={toppingUp()}
                  disabled={topUpProblem() !== null || !amount().trim()}
                >
                  Top up
                </Button>
              </div>
            </Field>
          </Show>
        </form>
      </div>
    </Section>
  );
}

// ── plans ───────────────────────────────────────────────────────────────────

function PlanButton(props: {
  plan: Plan;
  action: PlanAction;
  overview: Overview;
  busy: boolean;
  onCheckout: () => void;
  onDowngrade: () => void;
}) {
  const upgrade = () =>
    planRank(props.plan, props.overview.plans) >
    planRank(props.overview.plan, props.overview.plans);
  return (
    <Show
      when={props.action.kind !== "current"}
      fallback={<Badge tone="success">Current plan</Badge>}
    >
      <Show
        when={props.action.kind !== "sales"}
        fallback={
          // The contact plugin's form; plugins link to each other's pages, never import them.
          <LinkButton size="sm" variant="secondary" href="/contact?reason=Enterprise">
            Contact sales
          </LinkButton>
        }
      >
        <Show when={props.overview.can_manage && props.overview.provider}>
          <Show when={props.action.kind === "checkout"}>
            <Button
              size="sm"
              variant={upgrade() ? "default" : "secondary"}
              loading={props.busy}
              onClick={() => props.onCheckout()}
            >
              {upgrade() ? `Upgrade to ${props.plan.name}` : `Switch to ${props.plan.name}`}
            </Button>
          </Show>
          <Show when={props.action.kind === "downgrade"}>
            <Button size="sm" variant="secondary" onClick={() => props.onDowngrade()}>
              Move to {props.plan.name}
            </Button>
          </Show>
        </Show>
      </Show>
    </Show>
  );
}

export function PlansSection(props: {
  overview: Overview;
  busy: string | null;
  onCheckout: (plan: Plan) => void;
  onDowngrade: () => void;
}) {
  return (
    <Section
      title="Plans"
      description="Billed by time only: machine time and active builder hours. No flat seat fees; members are unlimited and viewers are free."
      class="mb-6 scroll-mt-6"
    >
      <div id="plans" class="grid gap-4 lg:grid-cols-3">
        <For each={props.overview.plans}>
          {(plan) => {
            const action = () => planAction(plan, props.overview);
            return (
              <Card
                class={cn(
                  "flex flex-col",
                  action().kind === "current" && "border-primary/40 ring-1 ring-primary/20",
                )}
              >
                <CardContent class="flex flex-1 flex-col gap-3 pt-5">
                  <div>
                    <p class="font-semibold">{plan.name}</p>
                    <p class="text-lg font-semibold tracking-tight">{price(plan)}</p>
                    <p class="text-xs text-muted-foreground">
                      {allowanceLabel(plan.limits?.builders)} builders · viewers free
                    </p>
                  </div>
                  <Show when={plan.description}>
                    <p class="text-sm text-muted-foreground">{plan.description}</p>
                  </Show>
                  <ul class="space-y-1 text-xs">
                    <For each={includedSummary(plan)}>{(line) => <li>{line} included</li>}</For>
                    <For each={plan.features}>
                      {(f) => <li class="text-muted-foreground">{featureLabel(f)}</li>}
                    </For>
                  </ul>
                  <div class="mt-auto pt-2">
                    <PlanButton
                      plan={plan}
                      action={action()}
                      overview={props.overview}
                      busy={props.busy === plan.key}
                      onCheckout={() => props.onCheckout(plan)}
                      onDowngrade={() => props.onDowngrade()}
                    />
                  </div>
                </CardContent>
              </Card>
            );
          }}
        </For>
      </div>
      <Show when={!props.overview.can_manage}>
        <p class="mt-3 text-xs text-muted-foreground">
          Only people who manage billing can change the plan.
        </p>
      </Show>
    </Section>
  );
}

// ── recent usage ────────────────────────────────────────────────────────────

export function RecentUsage(props: { feed: ReturnType<typeof createUsageFeed> }) {
  const feed = () => props.feed;
  return (
    <Section title="Recent usage" description="Every metered record, newest first. Updates live.">
      <Show
        when={!feed().error()}
        fallback={
          <ProblemState
            error={feed().error()}
            subject="usage"
            onRetry={feed().retry}
            class="py-8"
          />
        }
      >
        <Show when={feed().ready()} fallback={<Loading />}>
          <Show
            when={feed().items().length > 0}
            fallback={
              <EmptyState
                class="py-8"
                icon={<Gauge class="h-5 w-5" />}
                title="No usage yet"
                description="Runner time, builder time, hosting, servers and AI show up here as they are recorded."
              />
            }
          >
            <Table>
              <THead>
                <tr>
                  <Th>When</Th>
                  <Th>Meter</Th>
                  <Th align="right">Quantity</Th>
                  <Th>Source</Th>
                  <Th>Detail</Th>
                </tr>
              </THead>
              <tbody>
                <For each={feed().items()}>
                  {(e) => (
                    <Tr>
                      <Td class="whitespace-nowrap text-muted-foreground">
                        {formatDateTime(e.at)}
                      </Td>
                      <Td>{meterLabel(e.meter)}</Td>
                      <Td align="right" class="tabular-nums">
                        {quantity(e.meter, e.quantity)}
                      </Td>
                      <Td class="text-muted-foreground">{e.source}</Td>
                      <Td class="max-w-xs truncate text-muted-foreground">
                        <span title={e.detail ?? undefined}>{e.detail ?? "—"}</span>
                      </Td>
                    </Tr>
                  )}
                </For>
              </tbody>
            </Table>
            <LoadMore feed={feed()} />
          </Show>
        </Show>
      </Show>
    </Section>
  );
}
