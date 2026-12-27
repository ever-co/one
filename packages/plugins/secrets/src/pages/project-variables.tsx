import { api, useParams, useSearchParams } from "@ever-one/plugin-sdk";
import { Field, NativeSelect, PageHeader } from "@ever-one/ui";
import Variable from "lucide-solid/icons/variable";
import { createResource, createSignal, For, Show } from "solid-js";
import type { SuggestContext, Variable as Var } from "../model";
import { Received, VariablesOf } from "../variables";

// ── /projects/:projectId/variables ──────────────────────────────────────────

interface Environment {
  id: string;
  name: string;
}

interface Resource {
  id: string;
  name: string;
  kind: string;
}

const q = encodeURIComponent;
const names = (path: string) =>
  api.get<Var[]>(path).then(
    (list) => list.map((v) => v.name),
    // What cannot be listed is simply not offered while typing a reference.
    () => [] as string[],
  );

function Variables(props: { slug: string }) {
  // Where one is looking lives in the URL, so the view can be shared.
  const [search, setSearch] = useSearchParams<{ env?: string; res?: string }>();
  const [envs] = createResource(() =>
    api.get<Environment[]>(`/v1/resources/environments?project=${q(props.slug)}`),
  );
  const environment = () =>
    (envs.error ? [] : (envs() ?? [])).find((e) => e.name === search.env) ?? null;
  const [resources] = createResource(
    () => environment()?.name,
    (name) => api.get<Resource[]>(`/v1/resources?project=${q(props.slug)}&environment=${q(name)}`),
  );
  const resource = () =>
    (resources.error ? [] : (resources() ?? [])).find((r) => r.id === search.res) ?? null;

  // What a reference can name, for the completion: fetched once, kept as the tables change.
  const [workspaceNames] = createResource(() => names("/v1/secrets/variables?workspace=true"));
  const [projectNames] = createResource(() =>
    names(`/v1/secrets/variables?project=${q(props.slug)}`),
  );
  const [environmentNames] = createResource(
    () => environment()?.id,
    (id) => names(`/v1/secrets/variables?environment=${q(id)}`),
  );
  const [bindings] = createResource(() =>
    api.get<{ bindings: { label: string }[] }>("/v1/secrets/bindings").then(
      (b) => b.bindings.map((x) => x.label),
      () => [] as string[],
    ),
  );
  const [own, setOwn] = createSignal<string[]>([]);
  const context = (): SuggestContext => ({
    self: resource() ? own() : [],
    environment: environment() ? (environmentNames() ?? []) : [],
    project: projectNames() ?? [],
    workspace: workspaceNames() ?? [],
    resources: (resources.error ? [] : (resources() ?? []))
      .filter((r) => r.id !== resource()?.id)
      .map((r) => r.name),
    bindings: bindings() ?? [],
  });

  return (
    <>
      <div class="mb-4 flex flex-wrap items-end gap-3">
        <div class="min-w-52">
          <Field label="Where" for="variables-env">
            <NativeSelect
              id="variables-env"
              value={environment()?.name ?? ""}
              onChange={(event) =>
                setSearch({ env: event.currentTarget.value || undefined, res: undefined })
              }
            >
              <option value="">Shared by the project</option>
              <For each={envs.error ? [] : (envs() ?? [])}>
                {(e) => <option value={e.name}>{e.name}</option>}
              </For>
            </NativeSelect>
          </Field>
        </div>
        <Show when={environment()}>
          <div class="min-w-52">
            <Field label="Resource" for="variables-res">
              <NativeSelect
                id="variables-res"
                value={resource()?.id ?? ""}
                onChange={(event) => setSearch({ res: event.currentTarget.value || undefined })}
              >
                <option value="">The environment itself</option>
                <For each={resources.error ? [] : (resources() ?? [])}>
                  {(r) => (
                    <option value={r.id}>
                      {r.name} ({r.kind})
                    </option>
                  )}
                </For>
              </NativeSelect>
            </Field>
          </div>
        </Show>
      </div>
      <Show
        when={environment()}
        keyed
        fallback={
          <VariablesOf
            place={{ project: props.slug }}
            shared
            title="Shared by the project"
            description={`Values every resource of the project can refer to as \${{ project.NAME }}, or receives when they are inherited.`}
            context={context()}
          />
        }
      >
        {(env) => (
          <Show
            when={resource()}
            keyed
            fallback={
              <VariablesOf
                place={{ environment: env.id }}
                title={`The ${env.name} environment`}
                description={`Values of this environment only. Its resources refer to them as \${{ environment.NAME }}.`}
                context={context()}
              />
            }
          >
            {(res) => (
              <>
                <VariablesOf
                  place={{ resource: res.id }}
                  title={`${res.name} in ${env.name}`}
                  description="This resource's own variables. They win over a shared variable of the same name."
                  context={context()}
                  onNames={setOwn}
                />
                <Received resource={res.id} name={res.name} />
              </>
            )}
          </Show>
        )}
      </Show>
    </>
  );
}

export default function ProjectVariables() {
  const params = useParams<{ projectId: string }>();
  return (
    <>
      <PageHeader
        local="ever-one vars list --project <project>"
        title="Variables"
        description="What this project's resources are configured with: shared values, each environment's, and each resource's own. Secrets are write-only."
        icon={<Variable class="h-4 w-4" />}
      />
      <Show when={params.projectId} keyed>
        {(slug) => <Variables slug={slug} />}
      </Show>
    </>
  );
}
