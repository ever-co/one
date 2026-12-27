import {
  A,
  api,
  can,
  installedPlugins,
  projectCreateOptionsFor,
  useNavigate,
  useSearchParams,
} from "@ever-one/plugin-sdk";
import {
  Alert,
  Button,
  Card,
  CardContent,
  CopyAsCli,
  cn,
  Field,
  Input,
  NativeSelect,
  PageHeader,
  Spinner,
  TabPanel,
  Tabs,
  Textarea,
  toast,
} from "@ever-one/ui";
import Box from "lucide-solid/icons/box";
import Globe from "lucide-solid/icons/globe";
import Plus from "lucide-solid/icons/plus";
import {
  createEffect,
  createMemo,
  createResource,
  createSignal,
  For,
  type JSX,
  Show,
} from "solid-js";
import {
  connectHref,
  type DefaultsView,
  type Host,
  message,
  type Owner,
  type Project,
} from "../shared";

// ── /projects/new ───────────────────────────────────────────────────────────

function ConnectHost(props: { hosts: Host[]; back: string }) {
  return (
    <Alert tone="warning" title="Connect a Git host first">
      <p class="mb-3">
        An Ever Zero site lives in your own repository; Ever One creates and edits it as you. An app
        project does not need one.
      </p>
      <div class="flex flex-wrap gap-2">
        <For each={props.hosts.filter((h) => !h.connected && h.connect_url)}>
          {(h) => (
            <a
              href={connectHref(h, props.back) ?? "#"}
              rel="external"
              class="inline-flex h-9 items-center rounded-md bg-action px-4 text-sm font-medium text-action-foreground hover:bg-action-hover"
            >
              Connect {h.label}
            </a>
          )}
        </For>
      </div>
    </Alert>
  );
}

type ProjectKind = "app" | "zero";

/** One of the two kinds of project, as a card that is a radio button. */
function KindChoice(props: {
  value: ProjectKind;
  checked: boolean;
  onPick: (kind: ProjectKind) => void;
  icon: JSX.Element;
  title: string;
  children: JSX.Element;
}) {
  return (
    <label
      class={cn(
        "flex cursor-pointer items-start gap-3 rounded-lg border bg-card p-4 transition-colors focus-within:ring-2 focus-within:ring-ring",
        props.checked ? "border-primary bg-primary/5" : "border-border hover:border-border-strong",
      )}
    >
      <input
        type="radio"
        name="project-kind"
        class="sr-only"
        value={props.value}
        checked={props.checked}
        onChange={() => props.onPick(props.value)}
      />
      <span
        class={cn(
          "flex h-9 w-9 shrink-0 items-center justify-center rounded-lg border",
          props.checked
            ? "border-primary/20 bg-primary/10 text-primary"
            : "border-border bg-surface-secondary text-muted-foreground",
        )}
        aria-hidden="true"
      >
        {props.icon}
      </span>
      <span class="min-w-0">
        <span class="block text-sm font-medium">{props.title}</span>
        <span class="mt-0.5 block text-xs text-muted-foreground">{props.children}</span>
      </span>
    </label>
  );
}

/** The same create from a terminal, through the action the form calls. */
function createCommand(name: string): string {
  // The JSON sits in single quotes: a quote typed into the name must not end them.
  const json = JSON.stringify({ name, kind: "app" }).replaceAll("'", "'\\''");
  return ["ever-one call projects.create '", json, "'"].join("");
}

/** An app project (spec 022): a name is all it needs; its resources name their own sources. */
function AppProjectForm() {
  const navigate = useNavigate();
  const [name, setName] = createSignal("");
  const [visibility, setVisibility] = createSignal("private");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const created = await api.post<Project>("/v1/projects", {
        name: name().trim(),
        kind: "app",
        visibility: visibility(),
      });
      toast("Project created", {
        tone: "success",
        description: "It has production, preview and development. Add its first resource.",
      });
      navigate(["/projects/", encodeURIComponent(created.slug), "/resources"].join(""));
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Card class="mt-4">
      <CardContent class="pt-5">
        <form class="space-y-4" onSubmit={submit}>
          <Show when={error()}>
            <Alert tone="danger">{error()}</Alert>
          </Show>
          <Field
            label="Project name"
            for="app-name"
            hint="Letters, digits and dashes. It becomes the project's address, such as shop."
          >
            <Input
              id="app-name"
              required
              maxLength={100}
              autocomplete="off"
              placeholder="shop"
              value={name()}
              onInput={(e) => setName(e.currentTarget.value)}
            />
          </Field>
          <Field label="Visibility" for="app-visibility">
            <NativeSelect
              id="app-visibility"
              value={visibility()}
              onChange={(e) => setVisibility(e.currentTarget.value)}
            >
              <option value="private">Private</option>
              <option value="public">Public</option>
            </NativeSelect>
          </Field>
          <p class="text-xs text-muted-foreground">
            No repository is needed. The project gets the environments production, preview and
            development; each resource you add names its own image or source.
          </p>
          <CopyAsCli command={createCommand(name().trim() || "shop")} />
          <div class="flex justify-end">
            <Button type="submit" loading={busy()} disabled={!name().trim()}>
              Create project
            </Button>
          </div>
        </form>
      </CardContent>
    </Card>
  );
}

/**
 * The other ways to start a project that plugins offer (`projectCreateOptions`), such as deploying
 * a Git repository (spec 083 plan §8): each a link to the plugin's own page, which makes the
 * project. Only those the person may use are shown, and nothing when none is.
 */
function OtherStarts() {
  const options = createMemo(() => projectCreateOptionsFor(installedPlugins(), can));
  return (
    <Show when={options().length > 0}>
      <nav aria-labelledby="other-starts" class="mt-4">
        <h2 id="other-starts" class="mb-2 text-xs font-medium">
          Or start from
        </h2>
        <ul class="grid gap-3 sm:grid-cols-2">
          <For each={options()}>
            {(option) => (
              <li>
                <A
                  href={option.href}
                  class="flex h-full flex-col rounded-lg border border-border bg-card p-4 transition-colors hover:border-border-strong focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
                >
                  <span class="text-sm font-medium">{option.label}</span>
                  <Show when={option.description}>
                    {(description) => (
                      <span class="mt-0.5 text-xs text-muted-foreground">{description()}</span>
                    )}
                  </Show>
                </A>
              </li>
            )}
          </For>
        </ul>
      </nav>
    </Show>
  );
}

export default function NewProject() {
  const [params, setParams] = useSearchParams();
  // An import link is a Zero link; otherwise a new project is an app project unless asked.
  const kind = (): ProjectKind =>
    params.kind === "zero" || (params.kind !== "app" && params.tab === "import") ? "zero" : "app";
  return (
    <div class="mx-auto max-w-2xl">
      <PageHeader
        title="New project"
        description="A project groups what you run: its environments, and the resources in each."
        icon={<Plus class="h-4 w-4" />}
      />
      <fieldset>
        <legend class="mb-2 text-xs font-medium">What kind of project?</legend>
        <div class="grid gap-3 sm:grid-cols-2">
          <KindChoice
            value="app"
            checked={kind() === "app"}
            onPick={(k) => setParams({ kind: k, tab: undefined })}
            icon={<Box class="h-4 w-4" />}
            title="App project"
          >
            Apps, databases, jobs and volumes you host, from images or Git. No repository needed.
          </KindChoice>
          <KindChoice
            value="zero"
            checked={kind() === "zero"}
            onPick={(k) => setParams({ kind: k })}
            icon={<Globe class="h-4 w-4" />}
            title="Ever Zero site"
          >
            A site whose content, structure and history live in one Git repository.
          </KindChoice>
        </div>
      </fieldset>
      <OtherStarts />
      <Show when={kind() === "zero"} fallback={<AppProjectForm />}>
        <ZeroProjectForm />
      </Show>
    </div>
  );
}

/** An Ever Zero project: a new Git repository, or an existing one imported. */
function ZeroProjectForm() {
  const navigate = useNavigate();
  const [params, setParams] = useSearchParams();
  const tab = () => (params.tab === "import" ? "import" : "create");
  const [hosts] = createResource(() => api.get<Host[]>("/v1/projects/hosts"));
  const host = createMemo(() => hosts()?.find((h) => h.connected) ?? null);
  const [owners] = createResource(
    () => host()?.id,
    (id) => api.get<Owner[]>(`/v1/projects/hosts/${id}/owners`),
  );
  const [name, setName] = createSignal("");
  const [owner, setOwner] = createSignal("");
  // R45: the team's default visibility, until the person picks one.
  const [defaults] = createResource(() =>
    api.get<DefaultsView>("/v1/projects/defaults").catch(() => undefined),
  );
  const [picked, setVisibility] = createSignal<string | null>(null);
  const visibility = () =>
    picked() ?? defaults()?.defaults.visibility ?? defaults()?.builtIn.visibility ?? "private";
  // R41: how the project starts — a template, or a description in the person's words.
  const [seedKind, setSeedKind] = createSignal<"template" | "prompt">("template");
  const [template, setTemplate] = createSignal("");
  const [prompt, setPrompt] = createSignal("");
  const seed = () =>
    seedKind() === "prompt" && prompt().trim()
      ? { kind: "prompt", prompt: prompt().trim() }
      : seedKind() === "template" && template().trim()
        ? { kind: "template", template: template().trim() }
        : undefined;
  const [repoUrl, setRepoUrl] = createSignal("");
  const [branch, setBranch] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);

  createEffect(() => {
    const first = owners()?.[0];
    if (first && !owner()) setOwner(first.login);
  });

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    setBusy(true);
    setError(null);
    try {
      const created =
        tab() === "create"
          ? await api.post<Project>("/v1/projects", {
              name: name().trim(),
              owner: owner() || undefined,
              visibility: visibility(),
              provider: host()?.id,
              seed: seed(),
            })
          : await api.post<Project>("/v1/projects/import", {
              repo_url: repoUrl().trim(),
              name: name().trim() || undefined,
              branch: branch().trim() || undefined,
              visibility: visibility(),
            });
      toast(tab() === "create" ? "Project created" : "Repository imported", { tone: "success" });
      navigate(`/projects/${encodeURIComponent(created.slug)}`);
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div class="mt-4">
      <Show when={hosts()} fallback={<Spinner />}>
        {(list) => (
          <Show
            when={host()}
            fallback={<ConnectHost hosts={list()} back="/projects/new?kind=zero" />}
          >
            <Tabs
              value={tab()}
              onChange={(v) => setParams({ tab: v })}
              tabs={[
                { value: "create", label: "Create new" },
                { value: "import", label: "Import a repository" },
              ]}
            >
              <Card class="mt-4">
                <CardContent class="pt-5">
                  <form class="space-y-4" onSubmit={submit}>
                    <Show when={error()}>
                      <Alert tone="danger">{error()}</Alert>
                    </Show>
                    <TabPanel value="create">
                      <div class="grid gap-4 sm:grid-cols-2">
                        <Field label="Owner" for="owner" hint={`on ${host()?.label}`}>
                          <NativeSelect
                            id="owner"
                            value={owner()}
                            onChange={(e) => setOwner(e.currentTarget.value)}
                          >
                            <For each={owners()}>
                              {(o) => (
                                <option value={o.login}>
                                  {o.login}
                                  {o.kind === "organization" ? " (organization)" : ""}
                                </option>
                              )}
                            </For>
                          </NativeSelect>
                        </Field>
                        <Field label="Project name" for="name" hint="Also the repository name.">
                          <Input
                            id="name"
                            required
                            maxLength={100}
                            placeholder="acme-careers"
                            value={name()}
                            onInput={(e) => setName(e.currentTarget.value)}
                          />
                        </Field>
                      </div>
                      <fieldset class="mt-4 space-y-2">
                        <legend class="text-sm font-medium">Start from</legend>
                        <div class="flex flex-wrap gap-4 text-sm">
                          <label class="inline-flex items-center gap-2">
                            <input
                              type="radio"
                              name="seed"
                              checked={seedKind() === "template"}
                              onChange={() => setSeedKind("template")}
                            />
                            A template
                          </label>
                          <label class="inline-flex items-center gap-2">
                            <input
                              type="radio"
                              name="seed"
                              checked={seedKind() === "prompt"}
                              onChange={() => setSeedKind("prompt")}
                            />
                            A description
                          </label>
                        </div>
                        <Show
                          when={seedKind() === "prompt"}
                          fallback={
                            <Field
                              label="Template (optional)"
                              for="template"
                              hint="A template name, e.g. blog; empty starts blank."
                            >
                              <Input
                                id="template"
                                maxLength={64}
                                value={template()}
                                onInput={(e) => setTemplate(e.currentTarget.value)}
                              />
                            </Field>
                          }
                        >
                          <Field
                            label="What should it be?"
                            for="prompt"
                            hint="Recorded in the registry entry; 0 sets the project up from it."
                          >
                            <Textarea
                              id="prompt"
                              rows={3}
                              maxLength={1000}
                              value={prompt()}
                              onInput={(e) => setPrompt(e.currentTarget.value)}
                            />
                          </Field>
                        </Show>
                      </fieldset>
                    </TabPanel>
                    <TabPanel value="import">
                      <div class="space-y-4">
                        <Field
                          label="Repository"
                          for="repo"
                          hint="https://github.com/owner/repo or owner/repo"
                        >
                          <Input
                            id="repo"
                            required
                            value={repoUrl()}
                            onInput={(e) => setRepoUrl(e.currentTarget.value)}
                          />
                        </Field>
                        <div class="grid gap-4 sm:grid-cols-2">
                          <Field label="Display name (optional)" for="iname">
                            <Input
                              id="iname"
                              value={name()}
                              onInput={(e) => setName(e.currentTarget.value)}
                            />
                          </Field>
                          <Field
                            label="Branch (optional)"
                            for="branch"
                            hint="Default branch when empty."
                          >
                            <Input
                              id="branch"
                              value={branch()}
                              onInput={(e) => setBranch(e.currentTarget.value)}
                            />
                          </Field>
                        </div>
                      </div>
                    </TabPanel>
                    <Field label="Visibility" for="visibility">
                      <NativeSelect
                        id="visibility"
                        value={visibility()}
                        onChange={(e) => setVisibility(e.currentTarget.value)}
                      >
                        <option value="private">Private</option>
                        <option value="public">Public</option>
                      </NativeSelect>
                    </Field>
                    <div class="flex justify-end">
                      <Button type="submit" loading={busy()}>
                        {tab() === "create" ? "Create project" : "Import repository"}
                      </Button>
                    </div>
                  </form>
                </CardContent>
              </Card>
            </Tabs>
          </Show>
        )}
      </Show>
    </div>
  );
}
