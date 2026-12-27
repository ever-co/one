import { api, can, problemMessage, type ResourceTabProps, useNavigate } from "@ever-one/plugin-sdk";
import {
  Button,
  ConfirmByName,
  CopyAsCli,
  Field,
  Input,
  NativeSelect,
  Section,
  Switch,
  Textarea,
  toast,
} from "@ever-one/ui";
import { createResource, createSignal, For, Show } from "solid-js";
import { settingsOffer } from "../model";
import { PlaceDialog, targets } from "../placement";
import { placedOn } from "../rollout";
import {
  editableLabels,
  environments,
  type Kind,
  kinds,
  knownKinds,
  parseLabelLines,
  q,
  type Resource,
  resourceHref,
  validName,
} from "../shared";

// ── labels ──────────────────────────────────────────────────────────────────

function Labels(props: { resource: Resource; refetch: () => void }) {
  const [text, setText] = createSignal(editableLabels(props.resource.labels));
  const [busy, setBusy] = createSignal(false);
  const parsed = () => parseLabelLines(text());
  const changed = () => text().trim() !== editableLabels(props.resource.labels);

  const save = async (event: SubmitEvent) => {
    event.preventDefault();
    const labels = parsed();
    if (!labels) return;
    setBusy(true);
    try {
      await api.patch(`/v1/resources/${q(props.resource.id)}`, { labels });
      toast("Labels saved", { tone: "success" });
      props.refetch();
    } catch (e) {
      toast("Not saved", { tone: "danger", description: problemMessage(e) });
    }
    setBusy(false);
  };

  return (
    <Section
      title="Labels"
      description="Free tags for filtering lists and for selectors. One per line, as key=value or a bare key."
    >
      <form class="max-w-xl space-y-3" onSubmit={save}>
        <Field
          label="Labels"
          for="resource-labels-edit"
          hint="Up to 32. Keys are lower case; the platform's own (ever.…) are kept as they are."
          error={
            parsed()
              ? null
              : "A key is [a-z][a-z0-9_.-], not starting with ever.; a value has at most 63 characters."
          }
        >
          <Textarea
            id="resource-labels-edit"
            rows={4}
            class="font-mono text-xs"
            placeholder={"team=web\ntier"}
            value={text()}
            onInput={(e) => setText(e.currentTarget.value)}
          />
        </Field>
        <Button type="submit" loading={busy()} disabled={!parsed() || !changed()}>
          Save labels
        </Button>
      </form>
    </Section>
  );
}

// ── placement ───────────────────────────────────────────────────────────────

function Placement(props: { resource: Resource; placeable: boolean; refetch: () => void }) {
  // The team's targets and those offered to it (spec 024). A server without compute answers an
  // error: the section then shows the placement as its target's id.
  const [targetList] = createResource(() => targets().catch(() => []));
  const [placing, setPlacing] = createSignal(false);
  const placeable = () => props.placeable;
  return (
    <Section
      title="Where it runs"
      description="The target this resource is placed on. Without one it stays a definition and waits."
    >
      <div class="flex flex-wrap items-center gap-3">
        <span class="text-sm">
          <Show
            when={props.resource.placement}
            fallback={<span class="text-muted-foreground">No target yet.</span>}
          >
            Runs on{" "}
            <span class="font-mono font-medium">
              {placedOn(props.resource.placement, targetList() ?? [])}
            </span>
            <Show when={props.resource.placement?.pool}>
              {(pool) => <span class="text-muted-foreground"> · pool {pool()}</span>}
            </Show>
          </Show>
        </span>
        <Show when={placeable()}>
          <Button variant="secondary" size="sm" onClick={() => setPlacing(true)}>
            {props.resource.placement ? "Move" : "Place"}
          </Button>
        </Show>
      </div>
      <Show when={placing()}>
        <PlaceDialog
          resource={props.resource}
          targets={targetList() ?? []}
          onClose={(moved) => {
            setPlacing(false);
            if (moved) props.refetch();
          }}
        />
      </Show>
    </Section>
  );
}

// ── clone ───────────────────────────────────────────────────────────────────

function CloneForm(props: { resource: Resource; project: string }) {
  const navigate = useNavigate();
  const [envs] = createResource(() => environments(props.project).catch(() => []));
  const [picked, setPicked] = createSignal<string | null>(null);
  const [name, setName] = createSignal(props.resource.name);
  const [busy, setBusy] = createSignal(false);
  const others = () => (envs() ?? []).filter((e) => e.name !== props.resource.environment);
  // The usual clone is the same service in another environment, where its name is free; in this
  // environment the clone needs a name of its own.
  const destination = () => picked() ?? others()[0]?.name ?? props.resource.environment;
  const clash = () =>
    destination() === props.resource.environment && name().trim() === props.resource.name;
  const ok = () => validName(name().trim()) && !clash();

  const clone = async (event: SubmitEvent) => {
    event.preventDefault();
    if (!ok()) return;
    setBusy(true);
    try {
      const made = await api.post<Resource>(`/v1/resources/${q(props.resource.id)}/clone`, {
        to_environment: destination(),
        name: name().trim(),
      });
      toast(`Cloned to ${made.environment}`, {
        tone: "success",
        description: "The definition was copied. Secret values and data were not.",
      });
      navigate(resourceHref(props.project, made.environment, made.name));
    } catch (e) {
      toast("Not cloned", { tone: "danger", description: problemMessage(e) });
    }
    setBusy(false);
  };

  return (
    <Section
      title="Clone"
      description="A new resource with the same spec, placement and references, in this or another environment. It never copies secret values or data."
    >
      <form class="max-w-xl space-y-3" onSubmit={clone}>
        <div class="grid gap-3 sm:grid-cols-2">
          <Field label="To environment" for="clone-env">
            <NativeSelect
              id="clone-env"
              value={destination()}
              onChange={(e) => setPicked(e.currentTarget.value)}
            >
              <For each={others()}>{(e) => <option value={e.name}>{e.name}</option>}</For>
              <option value={props.resource.environment}>
                {props.resource.environment} (this one)
              </option>
            </NativeSelect>
          </Field>
          <Field
            label="Name"
            for="clone-name"
            error={
              clash()
                ? "This environment already has that name."
                : validName(name().trim())
                  ? null
                  : "A name is [a-z][a-z0-9-], up to 41 characters."
            }
          >
            <Input id="clone-name" value={name()} onInput={(e) => setName(e.currentTarget.value)} />
          </Field>
        </div>
        <Button type="submit" variant="secondary" loading={busy()} disabled={!ok()}>
          Clone
        </Button>
      </form>
    </Section>
  );
}

// ── danger zone ─────────────────────────────────────────────────────────────

function Danger(props: { resource: Resource; project: string; refetch: () => void }) {
  const navigate = useNavigate();
  const [kindList] = createResource(() => kinds().catch(() => [] as Kind[]));
  const [confirming, setConfirming] = createSignal(false);
  const dataBearing = () =>
    (kindList() ?? []).some((k) => k.id === props.resource.kind && k.data_bearing);
  // Setting the protection needs `resources:write`; clearing it needs `resources:delete`.
  const mayToggle = () => (props.resource.prevent_destroy ? can("resources:delete") : true);

  const protect = async (on: boolean) => {
    try {
      await api.patch(`/v1/resources/${q(props.resource.id)}`, { prevent_destroy: on });
      toast(on ? "Protected from deletion" : "Protection removed", { tone: "success" });
      props.refetch();
    } catch (e) {
      toast("Not changed", { tone: "danger", description: problemMessage(e) });
    }
  };

  const remove = async () => {
    try {
      // The name typed in the dialog goes with an unexported destroy (`confirm`).
      await api.delete(
        `/v1/resources/${q(props.resource.id)}${
          dataBearing() ? `?no_export=true&confirm=${q(props.resource.name)}` : ""
        }`,
      );
      toast(`${props.resource.name} deleted`, {
        tone: "success",
        description: "It stays under Deleted for 7 days and can be restored from there.",
      });
      navigate(`/projects/${encodeURIComponent(props.project)}/resources?view=deleted`);
      return true;
    } catch (e) {
      toast("Not deleted", { tone: "danger", description: problemMessage(e) });
      return false;
    }
  };

  return (
    <Section
      title="Danger zone"
      description="Deleting keeps a restorable copy for 7 days; after that the resource is purged for good."
      class="mb-6 border-destructive/30"
    >
      <div class="space-y-4">
        <div>
          <Switch
            checked={props.resource.prevent_destroy}
            disabled={!mayToggle()}
            onChange={(on) => void protect(on)}
            label="Protect from deletion"
          />
          <p class="mt-1 text-xs text-muted-foreground">
            While this is on, nobody can delete the resource, on any surface.
            <Show when={!mayToggle()}> Turning it off needs permission to delete resources.</Show>
          </p>
        </div>
        <Show when={can("resources:delete")}>
          <div class="flex flex-wrap items-center gap-3">
            <Button
              variant="destructive"
              disabled={props.resource.prevent_destroy}
              onClick={() => setConfirming(true)}
            >
              Delete this resource
            </Button>
            <Show when={props.resource.prevent_destroy}>
              <span class="text-xs text-muted-foreground">
                Turn off the protection above first.
              </span>
            </Show>
          </div>
        </Show>
        <CopyAsCli command={`ever-one resources delete ${props.resource.id}`} />
      </div>
      <ConfirmByName
        open={confirming()}
        onOpenChange={setConfirming}
        title={`Delete ${props.resource.name}?`}
        name={props.resource.name}
        cli={`ever-one resources delete ${props.resource.id}`}
        onConfirm={remove}
      >
        <p>
          The {props.resource.kind}{" "}
          <span class="font-medium text-foreground">{props.resource.name}</span> in{" "}
          {props.resource.environment} stops being part of this project. You can restore it for 7
          days; after that it is purged for good.
        </p>
        <Show when={dataBearing()}>
          <p class="text-destructive">
            This kind holds data. The data is destroyed when the resource is purged: export it first
            if you need it.
          </p>
        </Show>
      </ConfirmByName>
    </Section>
  );
}

// ── managed in place ────────────────────────────────────────────────────────

/**
 * Instead of placing, cloning and deleting, for a resource managed elsewhere (an adopted thing):
 * the server refuses those (`managed-elsewhere`), and its owner removes it.
 */
function ManagedInPlace() {
  return (
    <Section
      title="Managed in place"
      description="This resource stands for something that runs where it was found, without Ever One's deploys."
    >
      <p class="max-w-xl text-sm text-muted-foreground">
        It is not placed, cloned or deleted here. To stop managing it, release its adoption under
        Discovered → Adopted: the resource goes, and what runs at its place is not touched.
      </p>
    </Section>
  );
}

/** Instead of the sections that act, when the kinds could not be read. */
function KindsUnknown() {
  return (
    <p class="max-w-xl text-sm text-muted-foreground">
      Placing, cloning and deleting wait for the list of resource kinds, which could not be read.
      Reload the page to try again.
    </p>
  );
}

/**
 * The Settings tab: labels, where it runs, cloning, and the danger zone; for a resource managed
 * elsewhere, its labels only (the sections that act wait for the kinds, so none shows by mistake,
 * and none shows when they could not be read).
 */
export default function SettingsTab(props: ResourceTabProps) {
  const r = () => props.resource as Resource;
  const mayWrite = () => can("resources:write");
  const [kindList] = createResource(knownKinds);
  const offer = () => {
    const known = kindList();
    return known === undefined ? null : settingsOffer(r(), known);
  };
  return (
    <Show
      when={mayWrite()}
      fallback={
        <p class="text-sm text-muted-foreground">
          Your role can view this resource but not change it. Ask a team admin for access.
        </p>
      }
    >
      <Labels resource={r()} refetch={props.refetch} />
      <Show when={offer()}>
        {(o) => (
          <>
            <Show when={o().kindsUnknown}>
              <KindsUnknown />
            </Show>
            <Show when={o().managedInPlace}>
              <ManagedInPlace />
            </Show>
            <Show when={!o().managedInPlace && !o().kindsUnknown}>
              <Placement resource={r()} placeable={o().placement} refetch={props.refetch} />
            </Show>
            <Show when={o().clone}>
              <CloneForm resource={r()} project={props.project} />
            </Show>
            <Show when={o().danger}>
              <Danger resource={r()} project={props.project} refetch={props.refetch} />
            </Show>
          </>
        )}
      </Show>
    </Show>
  );
}
