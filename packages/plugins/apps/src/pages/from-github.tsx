import { can, me } from "@ever-one/plugin-sdk";
import { Button, CopyAsCli, Dialog, Field, Input, Switch } from "@ever-one/ui";
import { createSignal, Show } from "solid-js";
import { installCommand, workspaceId } from "../install";

function Instructions(props: { close: () => void; workspace: string }) {
  const [url, setUrl] = createSignal("");
  const [team, setTeam] = createSignal(false);
  const allowTeam = () => workspaceId(props.workspace) && can("app-document:read");
  const command = () =>
    team() && !allowTeam()
      ? undefined
      : installCommand(url(), team() ? props.workspace : undefined);
  const invalid = () => url().trim() !== "" && !installCommand(url());

  return (
    <Dialog
      open={true}
      onOpenChange={(open) => {
        if (!open) props.close();
      }}
      title="Install from GitHub"
      description="Run a signed App locally, even if it isn’t in the catalogue."
      footer={
        <Button variant="secondary" onClick={props.close}>
          Done
        </Button>
      }
    >
      <div class="space-y-5">
        <Field
          label="Public GitHub URL"
          for="app-github-url"
          hint="Paste the repository URL or a link to a specific release."
          error={
            invalid() ? "Use https://github.com/owner/repo or a /releases/tag/version link." : null
          }
        >
          <Input
            id="app-github-url"
            placeholder="https://github.com/owner/repo"
            autocomplete="off"
            spellcheck={false}
            value={url()}
            aria-invalid={invalid()}
            onInput={(e) => setUrl(e.currentTarget.value)}
          />
        </Field>
        <Show when={allowTeam()}>
          <Switch
            checked={team()}
            onChange={setTeam}
            label="Use workspace approval for this install"
          />
        </Show>
        <Show when={command()} keyed>
          {(line) => (
            <div class="space-y-3">
              <h3 class="text-sm font-semibold">Run in your terminal</h3>
              <CopyAsCli command={line} />
              <p class="text-sm text-muted-foreground">
                <Show
                  when={team()}
                  fallback="On first use, One asks for the publisher’s full SHA-256 fingerprint. Get it from the publisher through a separate trusted channel."
                >
                  One sends the public attachment (up to 1 MiB) to your configured server for
                  verification by {me()?.workspace.name}. You need a One connection and an approved
                  publisher. This won’t change saved local approvals.
                </Show>
              </p>
            </div>
          )}
        </Show>
      </div>
    </Dialog>
  );
}

export default function FromGitHub() {
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <Button variant="secondary" onClick={() => setOpen(true)}>
        Install from GitHub
      </Button>
      <Show when={open() ? (me()?.workspace.id ?? "local") : undefined} keyed>
        {(id) => <Instructions workspace={id} close={() => setOpen(false)} />}
      </Show>
    </>
  );
}
