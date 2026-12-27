import { A, api, can, installedPlugins, projectCardsFor, useNavigate } from "@ever-one/plugin-sdk";
import {
  Badge,
  Button,
  buttonVariants,
  ConfirmByName,
  Copyable,
  Field,
  formatDateTime,
  Loading,
  NativeSelect,
  PageHeader,
  Section,
  toast,
} from "@ever-one/ui";
import Box from "lucide-solid/icons/box";
import Plus from "lucide-solid/icons/plus";
import { createMemo, createSignal, For, Show, Suspense } from "solid-js";
import { Dynamic } from "solid-js/web";
import { type Detail, message, StatusBadge } from "../shared";

/**
 * An app project's overview: no repository, so the page is what the project runs, as cards the
 * other plugins contribute (`projectCards`: resources by environment, domains, …), then its
 * settings.
 */
export function AppProject(props: { project: Detail; onChange: () => void }) {
  const navigate = useNavigate();
  const slug = () => props.project.slug;
  const base = () => `/v1/projects/${encodeURIComponent(slug())}`;
  const cards = createMemo(() => projectCardsFor(installedPlugins()));
  const [visibility, setVisibility] = createSignal<string>(props.project.visibility);
  const [busy, setBusy] = createSignal(false);
  const [deleting, setDeleting] = createSignal(false);

  const save = async () => {
    setBusy(true);
    try {
      await api.patch(base(), { visibility: visibility() });
      toast("Saved", { tone: "success" });
      props.onChange();
    } catch (e) {
      toast("Could not save", { description: message(e), tone: "danger" });
    }
    setBusy(false);
  };

  const remove = async () => {
    try {
      await api.delete(`${base()}?confirm=${encodeURIComponent(slug())}`);
      toast("Project deleted", { tone: "success" });
      navigate("/");
      return true;
    } catch (e) {
      toast("Could not delete", { description: message(e), tone: "danger" });
      return false;
    }
  };

  return (
    <>
      <PageHeader
        title={props.project.name}
        description={`App project · ${props.project.visibility} · created ${formatDateTime(props.project.created_at)}`}
        icon={<Box class="h-4 w-4" />}
        actions={
          <>
            <StatusBadge status={props.project.status} />
            <Show when={can("resources:write")}>
              <A
                href={`/projects/${encodeURIComponent(slug())}/resources`}
                class={buttonVariants({ size: "sm" })}
              >
                <Plus class="h-4 w-4" /> New resource
              </A>
            </Show>
          </>
        }
      />
      <div class="mb-6 grid gap-4 @3xl/main:grid-cols-2">
        <For each={cards()}>
          {(card) => (
            <Suspense fallback={<Loading />}>
              <Dynamic component={card} projectId={slug()} />
            </Suspense>
          )}
        </For>
      </div>
      <Section title="Project" description="What identifies this project and who can see it.">
        <div class="max-w-xl space-y-4">
          <div class="flex flex-wrap items-center gap-2 text-sm">
            <span class="text-muted-foreground">Slug</span>
            <Copyable value={slug()} label="project slug" />
            <Badge>App project</Badge>
          </div>
          <Field label="Visibility" for="app-project-visibility">
            <NativeSelect
              id="app-project-visibility"
              value={visibility()}
              disabled={!can("projects:write")}
              onChange={(e) => setVisibility(e.currentTarget.value)}
            >
              <option value="private">Private</option>
              <option value="public">Public</option>
            </NativeSelect>
          </Field>
          <Button
            variant="secondary"
            loading={busy()}
            disabled={!can("projects:write") || visibility() === props.project.visibility}
            onClick={() => void save()}
          >
            Save
          </Button>
        </div>
      </Section>
      <Show when={can("projects:delete")}>
        <Section
          title="Delete project"
          description="Removes the project from Ever One. Delete or move its resources first."
          class="mb-6 border-destructive/30"
        >
          <Button variant="destructive" onClick={() => setDeleting(true)}>
            Delete project
          </Button>
        </Section>
        <ConfirmByName
          open={deleting()}
          onOpenChange={setDeleting}
          title={`Delete ${slug()}?`}
          name={slug()}
          confirmLabel="Delete project"
          onConfirm={remove}
        >
          <p>
            The project and its environments go. A project that still has resources is refused:
            delete or move them first.
          </p>
        </ConfirmByName>
      </Show>
    </>
  );
}
