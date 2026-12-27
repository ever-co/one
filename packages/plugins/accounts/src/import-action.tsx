/**
 * A project an account holds, on its Found page (spec 081 §7.3, a `foundItemActions` region):
 * "Import" plans its import (nothing is created yet) and shows the plan in a sheet, where it is
 * applied; the import's own page has the same plan at an address of its own.
 */
import { A, type FoundItemRef, type FoundPlace } from "@ever-one/plugin-sdk";
import { Alert, Button, Sheet, Spinner } from "@ever-one/ui";
import { createSignal, onMount, Show } from "solid-js";
import { type Applied, accounts, type Planned, say } from "./api";
import { ImportPlan } from "./import-plan";

export default function ImportAction(props: { item: FoundItemRef; place: FoundPlace }) {
  const [open, setOpen] = createSignal(false);
  return (
    <Show when={!props.item.gone_at}>
      <Button
        variant="secondary"
        size="sm"
        aria-label={`Import ${props.item.name || props.item.key}`}
        onClick={() => setOpen(true)}
      >
        Import
      </Button>
      <Show when={open()}>
        <ImportSheet item={props.item} onClose={() => setOpen(false)} />
      </Show>
    </Show>
  );
}

export function ImportSheet(props: { item: FoundItemRef; onClose: () => void }) {
  const [planned, setPlanned] = createSignal<Planned | null>(null);
  const [problem, setProblem] = createSignal<string | null>(null);
  const [applied, setApplied] = createSignal<Applied | null>(null);
  // The deploy flow a read of the import names (one applied elsewhere has one).
  const [flow, setFlow] = createSignal("");

  const plan = async () => {
    setProblem(null);
    try {
      setPlanned(await accounts.plan({ item: props.item.id }));
    } catch (e) {
      setProblem(say(e) || "The project could not be planned.");
    }
  };
  // The plan is made once, when the sheet opens; a changed plan is read from the import, which
  // keeps it, and so is an import taken elsewhere. The typed values stay while it is planned.
  onMount(() => void plan());

  const reread = async () => {
    const current = planned();
    if (!current) return plan();
    try {
      const again = await accounts.import(current.import);
      setFlow(again.flow);
      if (again.plan) setPlanned({ import: again.id, state: again.state, plan: again.plan });
    } catch (e) {
      setProblem(say(e));
    }
  };

  const name = () => props.item.name || props.item.key;
  // Escape, both Close buttons and a click outside all close through here. While an apply is on its
  // way none does: its answer links the deployment, and the sheet opened again would plan a second
  // import of the project (as for an adopt).
  const [applying, setApplying] = createSignal(false);
  const close = () => {
    if (applying()) return;
    props.onClose();
  };

  return (
    <Sheet
      open
      onOpenChange={(open) => {
        if (!open) close();
      }}
      title={`Import ${name()}`}
      description="Nothing is created until you import. Nothing at the provider changes."
      footer={
        <div class="flex w-full flex-wrap items-center justify-between gap-3">
          <Show when={planned()} fallback={<span />}>
            {(p) => (
              <A
                class="text-sm font-medium text-primary underline-offset-4 hover:underline"
                href={`/accounts/imports/${encodeURIComponent(p().import)}`}
              >
                Open the import's page
              </A>
            )}
          </Show>
          <Button variant="ghost" onClick={() => close()} disabled={applying()}>
            Close
          </Button>
        </div>
      }
    >
      <Show when={problem()}>
        {(p) => (
          <Alert tone="danger" class="mb-4" title="Not planned">
            {p()}
          </Alert>
        )}
      </Show>
      <Show
        when={planned()}
        fallback={
          <Show when={!problem()}>
            <p class="flex items-center gap-2 text-sm text-muted-foreground" role="status">
              <Spinner /> Reading the project…
            </p>
          </Show>
        }
      >
        {(p) => (
          <ImportPlan
            importId={p().import}
            plan={p().plan}
            state={applied()?.state || p().state}
            flow={applied()?.flow || flow()}
            file={null}
            needsFile={false}
            onReadAgain={() => void reread()}
            onApplied={setApplied}
            onBusy={setApplying}
          />
        )}
      </Show>
    </Sheet>
  );
}
