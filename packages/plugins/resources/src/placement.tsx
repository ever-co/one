import { api, problemMessage } from "@ever-one/plugin-sdk";
import { Alert, Button, Dialog, Field, NativeSelect, toast } from "@ever-one/ui";
import { createResource, createSignal, For, Show } from "solid-js";
import {
  partitionTargets,
  placementBody,
  planHeadline,
  type RolloutPlan,
  rolloutPlanLines,
  type StartedRollout,
  startedNote,
  type TargetOption,
  targetText,
} from "./rollout";
import { q, type Resource } from "./shared";

/** The targets this team can place on: its own and those offered to it. */
export const targets = () => api.get<TargetOption[]>("/v1/compute/targets?scope=all");

// ── the placement picker ────────────────────────────────────────────────────

/**
 * Picks the target a resource runs on (spec 024 / H03): the team's own targets, then those
 * offered to it. The value is a target id, or `""` for none.
 */
export function PlacementPicker(props: {
  id: string;
  value: string;
  targets: readonly TargetOption[];
  none: string;
  onChange: (target: string) => void;
}) {
  const groups = () => partitionTargets(props.targets);
  // A placement on a target the team can no longer see stays selectable, as its id.
  const unknown = () =>
    props.value !== "" && !props.targets.some((t) => t.id === props.value) ? props.value : null;
  return (
    <NativeSelect
      id={props.id}
      value={props.value}
      onChange={(e) => props.onChange(e.currentTarget.value)}
    >
      <option value="">{props.none}</option>
      <Show when={unknown()}>{(id) => <option value={id()}>{id()}</option>}</Show>
      <Show when={groups().own.length > 0}>
        <optgroup label="This team's">
          <For each={groups().own}>{(t) => <option value={t.id}>{targetText(t)}</option>}</For>
        </optgroup>
      </Show>
      <Show when={groups().offered.length > 0}>
        <optgroup label="Offered">
          <For each={groups().offered}>{(t) => <option value={t.id}>{targetText(t)}</option>}</For>
        </optgroup>
      </Show>
    </NativeSelect>
  );
}

/** Places a resource, or moves it to another target. */
export function PlaceDialog(props: {
  resource: Resource;
  targets: readonly TargetOption[];
  onClose: (moved: boolean) => void;
}) {
  const [target, setTarget] = createSignal(props.resource.placement?.target ?? "");
  const [arch, setArch] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [refused, setRefused] = createSignal<string | null>(null);
  const placed = () => props.resource.placement !== null;
  const picked = () => props.targets.find((t) => t.id === target());

  const save = async () => {
    setBusy(true);
    setRefused(null);
    try {
      await api.post(`/v1/resources/${q(props.resource.id)}/move`, placementBody(target(), arch()));
      toast(
        target() ? `${props.resource.name} is placed on ${picked()?.name ?? target()}` : "Unplaced",
        {
          tone: "success",
          description: placed()
            ? "The next rollout moves it: it is created on the new target before it leaves the old one."
            : "Roll it out to start it there.",
        },
      );
      props.onClose(true);
    } catch (error) {
      // The refusal names the rule (a capability, the placement policy): show it where it is read.
      setRefused(problemMessage(error));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose(false)}
      title={placed() ? `Move ${props.resource.name}` : `Place ${props.resource.name}`}
      description="The target this resource runs on. The placement is checked against what the target can do and the team's placement policy."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose(false)}>
            Cancel
          </Button>
          <Button loading={busy()} onClick={() => void save()}>
            {placed() ? "Move" : "Place"}
          </Button>
        </>
      }
    >
      <div class="space-y-3">
        <Field label="Target" for="place-target">
          <PlacementPicker
            id="place-target"
            value={target()}
            targets={props.targets}
            none="No placement"
            onChange={setTarget}
          />
        </Field>
        <Show when={(picked()?.capabilities.arch ?? []).length > 1}>
          <Field
            label="Architecture"
            for="place-arch"
            hint="Set it when the image is built for one architecture only."
          >
            <NativeSelect
              id="place-arch"
              value={arch()}
              onChange={(e) => setArch(e.currentTarget.value)}
            >
              <option value="">Any the target runs</option>
              <For each={picked()?.capabilities.arch ?? []}>
                {(a) => <option value={a}>{a}</option>}
              </For>
            </NativeSelect>
          </Field>
        </Show>
        <Show when={refused()}>
          {(why) => (
            <Alert tone="danger" title="This placement is refused">
              {why()}
            </Alert>
          )}
        </Show>
      </div>
    </Dialog>
  );
}

// ── the plan preview ────────────────────────────────────────────────────────

/**
 * What rolling the resource out would change (the dry run of `POST /v1/resources/<id>/plan`),
 * and the button that does it. Opening the dialog changes nothing.
 */
export function PlanDialog(props: {
  resource: Resource;
  canDeploy: boolean;
  onClose: (started: boolean) => void;
}) {
  const [plan, { refetch }] = createResource(() =>
    api.post<RolloutPlan>(`/v1/resources/${q(props.resource.id)}/plan`, {}),
  );
  const [busy, setBusy] = createSignal(false);

  const deploy = async () => {
    setBusy(true);
    try {
      const started = await api.post<StartedRollout>("/v1/deployments/rollouts", {
        resource: props.resource.id,
      });
      toast(started.queued ? "Rollout queued" : "Rollout started", {
        tone: "success",
        description: startedNote(started),
      });
      props.onClose(true);
    } catch (error) {
      toast("Rollout not started", { description: problemMessage(error), tone: "danger" });
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      open
      onOpenChange={(open) => !open && props.onClose(false)}
      title={`Roll out ${props.resource.name}`}
      description="What applying the resource's spec as it stands would change on its target. Nothing has been changed yet."
      footer={
        <>
          <Button variant="secondary" onClick={() => props.onClose(false)}>
            Close
          </Button>
          <Show when={props.canDeploy}>
            <Button
              loading={busy()}
              disabled={plan.loading || plan.error !== undefined}
              onClick={() => void deploy()}
            >
              Roll out
            </Button>
          </Show>
        </>
      }
    >
      <Show when={plan.error}>
        <Alert tone="danger" title="No plan">
          <p>{problemMessage(plan.error)}</p>
          <Button size="sm" variant="ghost" class="mt-2" onClick={() => void refetch()}>
            Try again
          </Button>
        </Alert>
      </Show>
      <Show when={plan.loading}>
        <p class="text-sm text-muted-foreground" role="status">
          Asking the target…
        </p>
      </Show>
      <Show when={!plan.error && plan()}>
        {(p) => (
          <div class="space-y-3 text-sm">
            <Alert tone={planHeadline(p()).tone} title={planHeadline(p()).text} />
            <ul class="max-h-72 space-y-1 overflow-y-auto font-mono text-xs">
              <For each={rolloutPlanLines(p().plan)}>{(line) => <li>{line}</li>}</For>
            </ul>
            <Show when={(p().plan.warnings ?? []).length > 0}>
              <ul class="list-disc space-y-0.5 pl-5 text-amber-700 dark:text-amber-400">
                <For each={p().plan.warnings ?? []}>{(w) => <li>{w}</li>}</For>
              </ul>
            </Show>
            <p class="text-xs text-muted-foreground">{p().summary}</p>
          </div>
        )}
      </Show>
    </Dialog>
  );
}
