import { can, type ResourceTabProps } from "@ever-one/plugin-sdk";
import {
  Alert,
  Badge,
  Button,
  Copyable,
  docsHref,
  formatDateTime,
  Section,
  StatusChip,
} from "@ever-one/ui";
import { createResource, createSignal, For, type JSX, Show } from "solid-js";
import { inPlace } from "../model";
import { PlanDialog } from "../placement";
import {
  isConverging,
  kindName,
  knownKinds,
  labelList,
  phaseHelp,
  type Resource,
  StateChip,
} from "../shared";

/** One fact of the details list: a term and its value. */
function Fact(props: { term: string; children: JSX.Element }) {
  return (
    <div class="flex items-start justify-between gap-4 border-b border-border py-2 text-sm last:border-0">
      <dt class="shrink-0 text-muted-foreground">{props.term}</dt>
      <dd class="min-w-0 text-right font-medium">{props.children}</dd>
    </div>
  );
}

/** A condition holds (`true`), does not (`false`), or its target has not said (`unknown`). */
const conditionTone = (status: string) =>
  status === "true" ? "success" : status === "false" ? "danger" : "neutral";
const conditionLabel = (status: string) =>
  status === "true" ? "Met" : status === "false" ? "Not met" : "Unknown";

/** The Overview tab: where the resource stands, where it runs and what it is. */
export default function OverviewTab(props: ResourceTabProps) {
  const r = () => props.resource as Resource;
  const phase = () => r().status.phase;
  const conditions = () => r().status.conditions ?? [];
  const labels = () => labelList(r().labels);
  const [planning, setPlanning] = createSignal(false);
  // A resource managed elsewhere (an adopted thing) has no target to wait for.
  const [kindList] = createResource(knownKinds);
  const managed = () => inPlace(r(), kindList() ?? []) !== null;

  return (
    <div class="grid gap-4 @4xl/main:grid-cols-5">
      <div class="@4xl/main:col-span-3">
        <Section title="Status" class="mb-4">
          <div class="flex flex-wrap items-center gap-2">
            <StateChip resource={r()} />
            <Show when={isConverging(r())}>
              <StatusChip
                tone="progress"
                label="Converging"
                detail={`${r().observed_generation}/${r().generation}`}
              />
            </Show>
          </div>
          <Show when={managed()}>
            <p class="mt-3 text-sm text-muted-foreground">
              It runs where it was found: Ever One does not deploy it, so it has no target and no
              releases. Its own tab says what it can be asked to do.
            </p>
          </Show>
          <Show when={!managed() && phaseHelp(phase())}>
            {(help) => <p class="mt-3 text-sm text-muted-foreground">{help()}</p>}
          </Show>
          <Show when={!managed() && phase() === "pending-target"}>
            <Alert class="mt-3" title="Nothing is wrong with it">
              A resource without a target is only a definition. See{" "}
              <a
                class="font-medium text-primary underline-offset-4 hover:underline"
                href={docsHref("platform/compute")}
                target="_blank"
                rel="noreferrer"
              >
                how targets work
                <span class="sr-only"> (opens in a new tab)</span>
              </a>
              .
            </Alert>
          </Show>
          <Show when={isConverging(r())}>
            <p class="mt-3 text-xs text-muted-foreground">
              Its target has seen change {r().observed_generation} of {r().generation}.
            </p>
          </Show>
          <Show when={conditions().length > 0}>
            <ul class="mt-4 space-y-2" aria-label="Conditions">
              <For each={conditions()}>
                {(c) => (
                  <li class="rounded-md border border-border px-3 py-2 text-sm">
                    <div class="flex flex-wrap items-center gap-2">
                      <span class="font-medium">{c.type}</span>
                      <StatusChip tone={conditionTone(c.status)} label={conditionLabel(c.status)} />
                      <Show when={c.reason}>
                        <span class="font-mono text-xs text-muted-foreground">{c.reason}</span>
                      </Show>
                    </div>
                    <Show when={c.message}>
                      <p class="mt-1 text-muted-foreground">{c.message}</p>
                    </Show>
                  </li>
                )}
              </For>
            </ul>
          </Show>
        </Section>
        <Section
          title="Labels"
          description="Free tags for filtering lists. The platform's own start with ever."
          class="mb-4"
        >
          <Show
            when={labels().length > 0}
            fallback={
              <p class="text-sm text-muted-foreground">No labels. Add them under Settings.</p>
            }
          >
            <div class="flex flex-wrap gap-1">
              <For each={labels()}>{(l) => <Badge>{l}</Badge>}</For>
            </div>
          </Show>
        </Section>
      </div>
      <div class="@4xl/main:col-span-2">
        <Section title="Details" class="mb-4">
          <dl>
            <Fact term="Kind">{kindName(r().kind)}</Fact>
            <Fact term="Environment">{r().environment}</Fact>
            <Fact term="Runs on">
              <Show
                when={r().placement}
                fallback={
                  <span class="font-normal text-muted-foreground">
                    {managed() ? "None: it runs where it was found" : "No target yet"}
                  </span>
                }
              >
                {(p) => (
                  <span class="font-mono text-xs">
                    {p().target}
                    <Show when={p().pool}>{(pool) => <> · pool {pool()}</>}</Show>
                  </span>
                )}
              </Show>
            </Fact>
            <Show when={r().placement && r().kind !== "zero-site" && !r().deleted_at}>
              <div class="border-b border-border py-2">
                <Button size="sm" variant="secondary" onClick={() => setPlanning(true)}>
                  Plan and roll out
                </Button>
              </div>
            </Show>
            <Fact term="Current release">
              <Show
                when={r().current_release_id}
                fallback={<span class="font-normal text-muted-foreground">None yet</span>}
              >
                {(id) => <Copyable value={id()} label="release id" />}
              </Show>
            </Fact>
            <Fact term="Protected from deletion">{r().prevent_destroy ? "Yes" : "No"}</Fact>
            <Fact term="Created">{formatDateTime(r().created_at)}</Fact>
            <Fact term="Last changed">{formatDateTime(r().updated_at)}</Fact>
          </dl>
        </Section>
      </div>
      <Show when={planning()}>
        <PlanDialog
          resource={r()}
          canDeploy={can("deployments:create")}
          onClose={(started) => {
            setPlanning(false);
            if (started) props.refetch();
          }}
        />
      </Show>
    </div>
  );
}
