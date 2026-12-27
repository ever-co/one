import { api, problemMessage } from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  CopyAsCli,
  Dialog,
  Field,
  FileDrop,
  PlanPreview,
  Switch,
  Textarea,
  toast,
} from "@ever-one/ui";
import { createSignal, For, Show } from "solid-js";
import { manifestOf, planRows } from "./model";
import type { Plan } from "./shared";

/**
 * Import a manifest: drop or paste a `ever-app.json` or a Compose file (spec 026 / H05: one
 * `stack`), see its plan as a table (what is created, updated, unchanged, or no longer in the file)
 * with the format's report, then apply that same plan. A JSON mistake is shown at its line and
 * column before anything is sent; a refusal from the server stays in the dialog with its reason.
 * Nothing is deleted by an import.
 */
export function ImportDialog(props: {
  slug: string;
  open: boolean;
  onClose: (done: boolean) => void;
}) {
  const [text, setText] = createSignal("");
  const [file, setFile] = createSignal("ever-app.json");
  const [plan, setPlan] = createSignal<Plan | null>(null);
  const [problem, setProblem] = createSignal<string | null>(null);
  const [busy, setBusy] = createSignal(false);
  const [unchanged, setUnchanged] = createSignal(false);

  const reset = () => {
    setPlan(null);
    setProblem(null);
  };

  const send = async (dry: boolean) => {
    const body = manifestOf(text());
    if ("problem" in body) {
      setProblem(body.problem);
      return;
    }
    setBusy(true);
    setProblem(null);
    try {
      const result = await api.post<Plan>("/v1/resources/import", {
        project: props.slug,
        manifest: body.manifest,
        plan: dry,
      });
      if (dry) {
        setPlan(result);
      } else {
        toast("Imported", {
          tone: "success",
          description: `${result.summary.create} created, ${result.summary.update} updated.`,
        });
        setText("");
        reset();
        props.onClose(true);
      }
    } catch (e) {
      setProblem(problemMessage(e));
    }
    setBusy(false);
  };

  return (
    <Dialog
      open={props.open}
      onOpenChange={(open) => {
        if (!open) {
          reset();
          props.onClose(false);
        }
      }}
      title="Import a manifest"
      description="A ever-app.json describes resources per environment; a Compose file becomes one stack. You see what changes before anything is written; resources the file no longer lists are kept."
      class="max-w-2xl"
      footer={
        <>
          <Button
            variant="ghost"
            onClick={() => {
              reset();
              props.onClose(false);
            }}
          >
            Cancel
          </Button>
          <Button
            variant="secondary"
            loading={busy() && !plan()}
            disabled={!text().trim()}
            onClick={() => void send(true)}
          >
            Plan
          </Button>
          <Button
            loading={busy() && Boolean(plan())}
            disabled={!plan()}
            onClick={() => void send(false)}
          >
            Apply the plan
          </Button>
        </>
      }
    >
      <div class="space-y-4">
        <FileDrop
          what="a ever-app.json or a Compose file"
          accept=".json,.yml,.yaml,application/json,application/yaml"
          onText={(content, name) => {
            setText(content);
            setFile(name);
            reset();
          }}
          onError={setProblem}
        />
        <Field label="Or paste it" for="manifest-text">
          <Textarea
            id="manifest-text"
            rows={8}
            class="font-mono text-xs"
            spellcheck={false}
            value={text()}
            onInput={(e) => {
              setText(e.currentTarget.value);
              reset();
            }}
          />
        </Field>
        <Show when={problem()}>
          <Alert tone="danger" title="Cannot plan this manifest">
            {problem()}
          </Alert>
        </Show>
        <Show when={plan()}>
          {(p) => (
            <div class="space-y-2">
              <div class="flex flex-wrap items-center justify-between gap-2">
                <h3 class="text-sm font-semibold">The plan</h3>
                <Switch checked={unchanged()} onChange={setUnchanged} label="Show unchanged" />
              </div>
              <PlanPreview
                rows={planRows(p())}
                caption="What the import changes"
                showUnchanged={unchanged()}
              />
              <Show when={(p().notes ?? []).length > 0}>
                <div class="space-y-1">
                  <h4 class="text-xs font-semibold">Not imported as written</h4>
                  <ul class="list-disc space-y-0.5 pl-5 text-xs text-muted-foreground">
                    <For each={p().notes}>{(note) => <li class="font-mono">{note}</li>}</For>
                  </ul>
                </div>
              </Show>
              <Show when={p().missing.length > 0}>
                <p class="text-xs text-muted-foreground">
                  A resource marked "Not in the file" stays: an import never deletes. Delete it from
                  its page, or import with pruning from the CLI.
                </p>
              </Show>
            </div>
          )}
        </Show>
        <CopyAsCli command={`ever-one resources import ${file()} --project ${props.slug} --plan`} />
      </div>
    </Dialog>
  );
}

/** Downloads the project's resources as a manifest (`GET /v1/resources/export`). */
export async function exportManifest(slug: string): Promise<void> {
  try {
    const manifest = await api.get<unknown>(
      `/v1/resources/export?project=${encodeURIComponent(slug)}`,
    );
    const blob = new Blob([`${JSON.stringify(manifest, null, 2)}\n`], {
      type: "application/json",
    });
    const url = URL.createObjectURL(blob);
    const link = document.createElement("a");
    link.href = url;
    link.download = `${slug}.ever-app.json`;
    document.body.append(link);
    link.click();
    link.remove();
    URL.revokeObjectURL(url);
    toast("Exported", { tone: "success", description: `${slug}.ever-app.json` });
  } catch (e) {
    toast("Not exported", { tone: "danger", description: problemMessage(e) });
  }
}
