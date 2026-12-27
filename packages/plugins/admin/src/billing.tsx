import { ApiProblem, api } from "@ever-one/plugin-sdk";
import { Badge, Button, Field, Input, Textarea } from "@ever-one/ui";
import { createResource, createSignal, For, Show } from "solid-js";
import {
  type BillingDetail,
  centsFrom,
  dollars,
  grantKey,
  MAX_GRANT_MINOR,
  periodLines,
} from "./model";
import { act, type Confirmation, ConfirmDialog, day, guarded, type TabProps } from "./shared";

const path = (id: string) => `/v1/billing/admin/${encodeURIComponent(id)}`;

/**
 * A team's billing, for staff: prepaid credit with recent grants, and the abuse hold. Hidden when
 * the installation has no `billing` plugin (the route answers 404).
 */
export function WorkspaceBilling(props: TabProps & { id: string; scopes: readonly string[] }) {
  const guard = guarded(props.stepUp);
  const [detail, { refetch }] = createResource(
    () => props.id,
    (id) =>
      guard(api.get<BillingDetail>(path(id))).catch((error: unknown) => {
        if (error instanceof ApiProblem && error.status === 404) return null;
        throw error;
      }),
  );
  const can = (scope: string) => props.scopes.includes(scope);
  return (
    <Show when={detail()}>
      {(b) => (
        <div class="space-y-4">
          <h3 class="text-sm font-semibold">Billing</h3>
          <dl class="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-sm">
            <dt class="text-muted-foreground">Prepaid credit</dt>
            <dd>{dollars(b().credit_minor)}</dd>
            <dt class="text-muted-foreground">Hold</dt>
            <dd>
              <Show when={b().hold} fallback="None">
                {(h) => (
                  <span>
                    <Badge tone="danger" class="mr-2">
                      On hold
                    </Badge>
                    {h().reason}
                    <span class="block text-[11px] text-muted-foreground">
                      since {day(h().at)} by <span class="font-mono">{h().by}</span>
                    </span>
                  </span>
                )}
              </Show>
            </dd>
          </dl>
          <Show when={b().period}>
            {(p) => (
              <div class="space-y-2">
                <p class="text-xs font-medium">
                  This period ({day(p().start)} – {day(p().end)}, {b().plan ?? "—"}):{" "}
                  {dollars(b().spent_minor)}
                </p>
                <table class="w-full text-xs">
                  <thead class="text-left text-muted-foreground">
                    <tr>
                      <th class="font-normal">Meter</th>
                      <th class="text-right font-normal">Used</th>
                      <th class="text-right font-normal">Included</th>
                      <th class="text-right font-normal">Charged</th>
                    </tr>
                  </thead>
                  <tbody>
                    <For each={periodLines(b())}>
                      {(l) => (
                        <tr>
                          <td class="font-mono">{l.meter}</td>
                          <td class="text-right tabular-nums">{l.used}</td>
                          <td class="text-right tabular-nums">{l.included}</td>
                          <td class="text-right tabular-nums">{dollars(l.overage_minor)}</td>
                        </tr>
                      )}
                    </For>
                    <For each={b().clusters ?? []}>
                      {(c) => (
                        <tr>
                          <td class="font-mono">{c.cluster}</td>
                          <td class="text-right tabular-nums">{c.node_minutes} node-min</td>
                          <td />
                          <td class="text-right tabular-nums">{dollars(c.fee_minor)}</td>
                        </tr>
                      )}
                    </For>
                  </tbody>
                </table>
                <p class="text-[11px] text-muted-foreground">
                  Builders: {b().builders?.count ?? 0}, {b().builders?.active_minutes ?? 0} active
                  minutes · not yet reported: {b().unreported ?? 0} · refused by the provider:{" "}
                  {b().refused ?? 0}
                </p>
              </div>
            )}
          </Show>
          <Show when={b().grants.length > 0}>
            <ul class="space-y-1 text-xs text-muted-foreground">
              <For each={b().grants}>
                {(g) => (
                  <li>
                    {day(g.at)}: {dollars(g.amount_minor)}, “{g.reason}”
                  </li>
                )}
              </For>
            </ul>
          </Show>
          <Show when={can("admin:billing")}>
            <GrantForm id={props.id} guard={guard} onDone={() => void refetch()} />
          </Show>
          <Show when={can("admin:abuse")}>
            <HoldControls
              id={props.id}
              held={b().hold !== null}
              guard={guard}
              onDone={() => void refetch()}
            />
          </Show>
        </div>
      )}
    </Show>
  );
}

type Guard = ReturnType<typeof guarded>;

function GrantForm(props: { id: string; guard: Guard; onDone: () => void }) {
  const [amount, setAmount] = createSignal("");
  const [reason, setReason] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  // One key per intended grant: a double submit or a retry grants once.
  let key = grantKey();
  const submit = async (e: Event) => {
    e.preventDefault();
    const cents = centsFrom(amount());
    if (cents === null || cents < 1 || cents > MAX_GRANT_MINOR) {
      return setError(`Enter an amount between $0.01 and ${dollars(MAX_GRANT_MINOR)}.`);
    }
    if (!reason().trim()) return setError("Say why (it is recorded in the audit log).");
    setError(null);
    setBusy(true);
    const ok = await act(
      () =>
        props.guard(
          api.post(`${path(props.id)}/credit`, {
            amount_minor: cents,
            reason: reason().trim(),
            key,
          }),
        ),
      { done: `Granted ${dollars(cents)} of credit`, failed: "The grant did not go through" },
    );
    setBusy(false);
    if (ok) {
      key = grantKey();
      setAmount("");
      setReason("");
      props.onDone();
    }
  };
  return (
    <form class="space-y-3 rounded-md border p-3" onSubmit={(e) => void submit(e)}>
      <p class="text-sm font-medium">Grant prepaid credit</p>
      <Field label="Amount (USD)" for={`grant-amount-${props.id}`} error={error()}>
        <Input
          id={`grant-amount-${props.id}`}
          inputMode="decimal"
          placeholder="25.00"
          value={amount()}
          onInput={(e) => setAmount(e.currentTarget.value)}
        />
      </Field>
      <Field label="Reason" for={`grant-reason-${props.id}`}>
        <Input
          id={`grant-reason-${props.id}`}
          maxLength={500}
          value={reason()}
          onInput={(e) => setReason(e.currentTarget.value)}
        />
      </Field>
      <Button type="submit" loading={busy()}>
        Grant credit
      </Button>
    </form>
  );
}

function HoldControls(props: { id: string; held: boolean; guard: Guard; onDone: () => void }) {
  const [reason, setReason] = createSignal("");
  const [error, setError] = createSignal<string | null>(null);
  const [confirming, setConfirming] = createSignal<Confirmation | null>(null);
  const place = () => {
    if (!reason().trim())
      return setError("Say why (staff see it; the team is told to contact support).");
    setError(null);
    setConfirming({
      title: "Put this team on hold?",
      description:
        "Consoles, tasks, deploys and model calls stop starting until the hold is released. Reading, exporting and deleting still work.",
      action: "Hold the team",
      run: async () => {
        const ok = await act(
          () => props.guard(api.put(`${path(props.id)}/hold`, { reason: reason().trim() })),
          { done: "The team is on hold", failed: "The hold was not placed" },
        );
        if (ok) {
          setReason("");
          props.onDone();
        }
        return ok;
      },
    });
  };
  const release = () =>
    setConfirming({
      title: "Release the hold?",
      description: "The team can start work again at once.",
      action: "Release",
      run: async () => {
        const ok = await act(() => props.guard(api.delete(`${path(props.id)}/hold`)), {
          done: "The hold is released",
          failed: "The hold was not released",
        });
        if (ok) props.onDone();
        return ok;
      },
    });
  return (
    <div class="space-y-3 rounded-md border p-3">
      <p class="text-sm font-medium">Abuse hold</p>
      <Show
        when={props.held}
        fallback={
          <>
            <Field label="Reason" for={`hold-reason-${props.id}`} error={error()}>
              <Textarea
                id={`hold-reason-${props.id}`}
                rows={2}
                maxLength={500}
                value={reason()}
                onInput={(e) => setReason(e.currentTarget.value)}
              />
            </Field>
            <Button variant="destructive" onClick={place}>
              Put on hold
            </Button>
          </>
        }
      >
        <Button variant="secondary" onClick={release}>
          Release the hold
        </Button>
      </Show>
      <Show when={confirming()} keyed>
        {(c) => <ConfirmDialog confirmation={c} onClose={() => setConfirming(null)} />}
      </Show>
    </div>
  );
}
