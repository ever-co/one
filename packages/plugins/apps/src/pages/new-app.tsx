import { me } from "@ever-one/plugin-sdk";
import {
  Button,
  CopyButton,
  Dialog,
  Field,
  Input,
  NativeSelect,
  Switch,
  TabPanel,
  Tabs,
} from "@ever-one/ui";
import { createResource, createSignal, Show } from "solid-js";
import { buildRequest, starterCommand } from "../creation";
import StarterHandoff, { maySave, offersTemplates } from "./starter-handoff";

function Template() {
  const [offers] = createResource(maySave, offersTemplates);
  const [name, setName] = createSignal("field-notes");
  const [template, setTemplate] = createSignal("static");
  const [git, setGit] = createSignal(true);
  const [allowPublic, setPublic] = createSignal(false);
  const command = () => starterCommand(name(), template(), git(), allowPublic());
  return (
    <div class="space-y-4">
      <Field
        for="starter-name"
        label="Folder name"
        hint="Use a new folder in your current directory."
        error={
          !command()
            ? "Use 1–32 lowercase letters, digits or hyphens. Start with a letter and finish with a letter or digit."
            : null
        }
      >
        <Input
          id="starter-name"
          value={name()}
          autocomplete="off"
          spellcheck={false}
          aria-invalid={!command()}
          onInput={(e) => setName(e.currentTarget.value)}
        />
      </Field>
      <Field for="starter-type" label="Starter">
        <NativeSelect
          id="starter-type"
          value={template()}
          onChange={(e) => {
            setPublic(false);
            setTemplate(e.currentTarget.value);
          }}
        >
          <option value="static">Static website</option>
          <option value="web">Web app with SQLite</option>
          <option value="worker">JavaScript worker</option>
        </NativeSelect>
      </Field>
      <div class="space-y-1 text-sm text-muted-foreground">
        <Show
          when={template() === "static"}
          fallback={
            <>
              <p>
                {template() === "web"
                  ? "A notes app with test users, roles and a local database. Choose Ana to edit notes."
                  : "A worker with a health check. Edit dist/index.js to change the response."}
              </p>
              <p>Use Linux x86-64 or WSL with the One worker runtime and Bubblewrap.</p>
            </>
          }
        >
          <p>Edit public/index.html to change the page. The preview updates when you save.</p>
        </Show>
      </div>
      <Switch checked={git()} onChange={setGit} label="Create a Git repository and first commit" />
      <Show when={template() === "static"}>
        <Switch
          checked={allowPublic()}
          onChange={setPublic}
          label="Allow public access when deployed"
        />
        <Show when={allowPublic()}>
          <p class="text-sm text-muted-foreground">
            Anyone could read the published files. The preview stays on your computer.
          </p>
        </Show>
      </Show>
      {/* Git is a local choice and does not change a saved selection. */}
      <Show keyed when={command() && `${name()}:${template()}:${allowPublic()}`}>
        {(_selection) => (
          <StarterHandoff
            line={command() ?? ""}
            name={name()}
            template={template()}
            git={git()}
            enabled={!allowPublic() && !!offers()}
          />
        )}
      </Show>
    </div>
  );
}

function OwnAgent() {
  const [idea, setIdea] = createSignal("");
  const request = () => buildRequest(idea());
  return (
    <div class="space-y-4">
      <Field
        label="App idea (optional)"
        for="starter-idea"
        hint="Use a short description without confidential information. It stays in this tab until you copy it."
        error={
          !request()
            ? "Use words, spaces, commas and hyphens only. Keep the idea within 300 bytes and each word within 32 characters."
            : null
        }
      >
        <Input
          id="starter-idea"
          autocomplete="off"
          value={idea()}
          aria-invalid={!request()}
          onInput={(e) => setIdea(e.currentTarget.value)}
          placeholder="A shared reading list"
        />
      </Field>
      <Show when={request()} keyed>
        {(text) => (
          <div class="space-y-2">
            <div class="flex flex-wrap items-center justify-between gap-2">
              <h3 class="text-sm font-semibold">Build with your own agent</h3>
              <CopyButton label="" value={text}>
                Copy prompt
              </CopyButton>
            </div>
            <pre
              tabindex="0"
              class="max-h-60 overflow-auto whitespace-pre-wrap rounded-md border border-border bg-surface-secondary p-3 text-xs leading-relaxed [overflow-wrap:anywhere]"
            >
              {text}
            </pre>
            <p class="text-sm text-muted-foreground">
              Paste this prompt into your coding tool. It asks for a local preview and stops before
              adding permissions or deploying.
            </p>
          </div>
        )}
      </Show>
    </div>
  );
}

function Create(props: { close: () => void }) {
  const [mode, setMode] = createSignal("template");
  return (
    <Dialog
      open
      onOpenChange={(open) => {
        if (!open) props.close();
      }}
      title="New app"
      description="Start locally with the Ever CLI. No cloud account is required."
      footer={
        <Button variant="secondary" onClick={props.close}>
          Done
        </Button>
      }
    >
      <div class="min-w-0 space-y-4">
        <Tabs
          segmented
          value={mode()}
          onChange={setMode}
          tabs={[
            { value: "template", label: "Starter template" },
            { value: "agent", label: "My coding agent" },
          ]}
        >
          <TabPanel value="template" class="mt-4">
            <Template />
          </TabPanel>
          <TabPanel value="agent" class="mt-4">
            <OwnAgent />
          </TabPanel>
        </Tabs>
      </div>
    </Dialog>
  );
}

export default function NewApp() {
  const [open, setOpen] = createSignal(false);
  return (
    <>
      <Button onClick={() => setOpen(true)}>New app</Button>
      <Show when={open() ? (me()?.workspace.id ?? "local") : undefined} keyed>
        {(_workspace) => <Create close={() => setOpen(false)} />}
      </Show>
    </>
  );
}
