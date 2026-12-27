import { api, useLiveQuery } from "@ever-one/plugin-sdk";
import { Button, Dialog, Field, NativeSelect, Switch, toast } from "@ever-one/ui";
import { createEffect, createSignal, For, on, Show } from "solid-js";
import { failed, shortRelease, topics } from "./shared";

// ── a resource's rollback and promotion (spec 031 decisions 18 to 20) ───────

/** A release a person can pick: its id and what it was. */
export interface ReleaseChoice {
  id: string;
  label: string;
}

/**
 * Roll a resource back to an earlier release (decision 18). By default the release brings its own
 * configuration back; "keep the current configuration" redeploys the old workload with today's.
 * "Code and data" restores the snapshots taken before the deployment it rolls back from.
 */
export function RollbackDialog(props: {
  open: boolean;
  onClose: () => void;
  onDone?: () => void;
  resource: string;
  /** The releases it can go back to, newest first. */
  releases: ReleaseChoice[];
  /** The release picked when it opens (the one before the current one when absent). */
  to?: string;
}) {
  const [to, setTo] = createSignal("");
  const [keepConfig, setKeepConfig] = createSignal(false);
  const [withData, setWithData] = createSignal(false);
  const [commands, setCommands] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  createEffect(
    on(
      () => props.open,
      (open) => {
        if (!open) return;
        setTo(props.to ?? props.releases[0]?.id ?? "");
        setKeepConfig(false);
        setWithData(false);
        setCommands(false);
      },
    ),
  );
  const run = async () => {
    setBusy(true);
    try {
      await api.post(`/v1/deployments/resources/${encodeURIComponent(props.resource)}/rollback`, {
        ...(to() ? { to: to() } : {}),
        keep_config: keepConfig(),
        with_data: withData(),
        run_release_commands: commands(),
      });
      toast("Rolling back", {
        description: `Back to ${shortRelease(to())}: its deployment shows the progress.`,
        tone: "success",
      });
      props.onClose();
      props.onDone?.();
    } catch (error) {
      failed("Could not roll back", error);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => !open && props.onClose()}
      title="Roll back this resource?"
      description="Nothing is rebuilt: an earlier release goes live again through a rollout, with its health checks."
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Cancel
          </Button>
          <Button
            variant="destructive"
            loading={busy()}
            disabled={!to()}
            onClick={() => void run()}
          >
            Roll back
          </Button>
        </>
      }
    >
      <div class="space-y-4">
        <Field label="Release" for="rollback-release">
          <NativeSelect
            id="rollback-release"
            value={to()}
            onChange={(e) => setTo(e.currentTarget.value)}
          >
            <For each={props.releases}>{(r) => <option value={r.id}>{r.label}</option>}</For>
          </NativeSelect>
        </Field>
        <div class="flex flex-col gap-3">
          <Switch
            checked={keepConfig()}
            onChange={setKeepConfig}
            label="Keep today's configuration (variables and settings)"
          />
          <Switch
            checked={withData()}
            onChange={setWithData}
            label="Code and data: restore the snapshots taken before the deployment it undoes"
          />
          <Switch
            checked={commands()}
            onChange={setCommands}
            label="Run the release commands again"
          />
        </div>
      </div>
    </Dialog>
  );
}

interface Environment {
  id: string;
  name: string;
  kind: string;
  protected: boolean;
}

/**
 * Promote a resource's release into another environment (decision 19): the same images, with the
 * target environment's own configuration. The target's approvals and windows still apply.
 */
export function PromoteDialog(props: {
  open: boolean;
  onClose: () => void;
  onDone?: () => void;
  resource: string;
  /** The project's slug. */
  project: string;
  /** The environment it is in now, left out of the choices. */
  from: string;
  /** The release promoted (the resource's current one when absent). */
  release?: string;
}) {
  const [environments] = useLiveQuery(
    () =>
      api.get<Environment[]>(
        `/v1/resources/environments?project=${encodeURIComponent(props.project)}`,
      ),
    topics,
  );
  const targets = () =>
    environments.error ? [] : (environments() ?? []).filter((e) => e.name !== props.from);
  const [target, setTarget] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  createEffect(
    on(
      () => [props.open, targets().length] as const,
      ([open]) => {
        if (open && !targets().some((e) => e.name === target()))
          setTarget(targets()[0]?.name ?? "");
      },
    ),
  );
  const run = async () => {
    setBusy(true);
    try {
      await api.post(`/v1/deployments/resources/${encodeURIComponent(props.resource)}/promote`, {
        to_environment: target(),
        ...(props.release ? { release: props.release } : {}),
      });
      toast(`Promoting to ${target()}`, {
        description: "Its deployment there shows the progress.",
        tone: "success",
      });
      props.onClose();
      props.onDone?.();
    } catch (error) {
      failed("Could not promote", error);
    } finally {
      setBusy(false);
    }
  };
  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => !open && props.onClose()}
      title="Promote this release?"
      description={`The same images as ${props.release ? shortRelease(props.release) : "the current release"} run in the environment you pick, with that environment's own configuration.`}
      footer={
        <>
          <Button variant="secondary" onClick={props.onClose}>
            Cancel
          </Button>
          <Button loading={busy()} disabled={!target()} onClick={() => void run()}>
            Promote
          </Button>
        </>
      }
    >
      <Show
        when={targets().length > 0}
        fallback={
          <p class="text-sm text-muted-foreground">
            This project has no other environment to promote into.
          </p>
        }
      >
        <Field label="Environment" for="promote-environment">
          <NativeSelect
            id="promote-environment"
            value={target()}
            onChange={(e) => setTarget(e.currentTarget.value)}
          >
            <For each={targets()}>
              {(e) => (
                <option value={e.name}>
                  {e.name}
                  {e.protected ? " (protected)" : ""}
                </option>
              )}
            </For>
          </NativeSelect>
        </Field>
      </Show>
    </Dialog>
  );
}
