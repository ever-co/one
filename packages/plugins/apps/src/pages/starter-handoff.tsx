import { api, can, me } from "@ever-one/plugin-sdk";
import { Button, CopyAsCli } from "@ever-one/ui";
import { createSignal, onCleanup, Show } from "solid-js";

const ulid = /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/;

export const maySave = () =>
  can("app-studio:read") && can("app-studio:create") && ulid.test(me()?.workspace.id ?? "");

export async function offersTemplates() {
  try {
    const settings = await api.get<{ kinds: string[] }>("/v1/app-studio/settings");
    return settings.kinds.includes("template");
  } catch {
    // Offline and disabled servers still support local starter commands.
    return false;
  }
}

// One retry identity per selection. Never derive it from a project or person.
function requestKey() {
  const alphabet = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
  let key = "";
  let time = Date.now();
  for (let i = 0; i < 10; i++) {
    key = alphabet.charAt(time % 32) + key;
    time = Math.floor(time / 32);
  }
  for (const byte of crypto.getRandomValues(new Uint8Array(16))) key += alphabet.charAt(byte % 32);
  return key;
}

interface Preview {
  name: string;
  template_id: string;
  public: boolean;
  digest: string;
}

interface Session {
  id: string;
  kind: string;
  template_id: string;
  source: Preview;
  workspace_id: string;
  status: string;
  step: string;
}

/** Mount once for a validated local command. No project data leaves this
 * dialog until the person asks to save the private starter. */
export default function StarterHandoff(props: {
  line: string;
  name: string;
  template: string;
  git: boolean;
  enabled: boolean;
}) {
  const workspace = me()?.workspace.id;
  const [id, setId] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [message, setMessage] = createSignal("");
  let request = "";
  let active = true;
  onCleanup(() => {
    active = false;
  });
  const available = () => active && props.enabled && maySave() && workspace === me()?.workspace.id;
  const saved = () => available() && !!id();
  const command = () =>
    saved()
      ? `ever one app sessions open ${id()} --workspace ${workspace}${props.git ? "" : " --no-git"} && cd ./${props.name} && ever one dev`
      : props.line;

  async function save() {
    if (!available() || busy() || !workspace) return;
    const template_id = `builtin:${props.template}`;
    const name = props.name;
    const selection = { template_id, name };
    const matches = (preview: Preview) =>
      preview.name === name &&
      preview.template_id === template_id &&
      preview.public === false &&
      /^sha256:[0-9a-f]{64}$/.test(preview.digest);
    setBusy(true);
    setMessage("");
    try {
      request ||= requestKey();
      const preview = await api.post<Preview>("/v1/actions/app-studio.templates.get", {
        input: selection,
      });
      if (!available()) return;
      if (!matches(preview)) throw new Error("Starter mismatch");
      const row = await api.post<Session>("/v1/app-studio/sessions", {
        ...selection,
        workspace_id: workspace,
        request_key: request,
        kind: "template",
        digest: preview.digest,
      });
      if (!available()) return;
      if (
        row.workspace_id !== workspace ||
        row.kind !== "template" ||
        row.status !== "waiting" ||
        row.step !== "starter_ready" ||
        row.template_id !== template_id ||
        !matches(row.source) ||
        row.source.digest !== preview.digest ||
        !row.id.startsWith("crs_") ||
        !ulid.test(row.id.slice(4))
      ) {
        throw new Error("Unexpected session");
      }
      setId(row.id);
    } catch {
      setMessage(
        "Could not confirm the save. Retry here or check ever one app sessions list. The local command still works.",
      );
    } finally {
      setBusy(false);
    }
  }

  return (
    <div class="space-y-2">
      <h3 class="text-sm font-semibold" aria-live="polite">
        {saved() ? "Starter saved to this workspace" : "Run in your terminal"}
      </h3>
      <CopyAsCli command={command()} />
      <p class="text-sm text-muted-foreground">
        {saved()
          ? "Use a CLI connected to this workspace. The selection expires in 30 days. Your changes stay on your computer."
          : "Open the address One prints. Stop the preview with Ctrl+C."}
      </p>
      <Show when={available() && !saved()}>
        <Button variant="secondary" disabled={busy()} onClick={save}>
          {busy() ? "Saving…" : "Save starter to workspace"}
        </Button>
        <p class="text-sm text-muted-foreground">
          Save the folder name and private starter for another computer. Workspace managers can see
          this choice.
        </p>
        <Show when={message()}>
          <p role="alert" class="text-sm text-destructive">
            {message()}
          </p>
        </Show>
      </Show>
    </div>
  );
}
